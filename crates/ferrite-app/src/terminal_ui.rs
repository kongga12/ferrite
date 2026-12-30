//! 통합 터미널 창(Ctrl+`). 셸 탭과 실행 구성 탭을 여러 개 둔다. 화면은 ferrite-term의 스냅샷을 칸
//! 단위로 그리고, 키·글자·IME·붙여넣기를 셸로 보낸다. 앱 단축키(Ctrl+S 등)는 앱이 먼저 받는다.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

use eframe::egui::{
    self, Color32, Event, EventFilter, FontId, ImeEvent, Key, KeyboardShortcut, Modifiers,
    PointerButton, Pos2, Rect, Sense, Stroke, Vec2,
};
use ferrite_core::console_link;
use ferrite_core::run::RunConfig;
use ferrite_core::search::SearchQuery;
use ferrite_core::test_report::Frame;
use ferrite_term::{Cell, Mods, Options, Paint, Snapshot, Spot, Step, Terminal};

/// 처음 띄울 때의 크기(그린 뒤 패널 크기에 맞춘다).
const INITIAL: (u16, u16) = (100, 20);
/// 탭 이름의 최대 글자 수.
const TITLE_CHARS: usize = 24;
/// 크기가 이만큼(초) 그대로면 터미널에 알린다. ConPTY가 다시 그리는 데는 몇 ms가 걸린다.
const SETTLE: f64 = 0.1;
/// 터미널과 디버그 출력에서 찾기를 여는 키. 셸이 쓰는 다른 Ctrl+글자와 달리 터미널 창이 먼저 받는다.
pub const FIND: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::F);
/// 메뉴에 적는 키. 누르면 운영체제의 복사·붙여넣기 이벤트로 온다.
pub const COPY: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::C);
const PASTE: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::V);

struct Tab {
    terminal: Terminal,
    number: usize,
    /// 띄운 폴더. 출력에 적힌 상대 경로의 기준이다(셸에서 폴더를 옮기면 모른다).
    dir: PathBuf,
    /// 실행 구성 탭이면 그 구성 이름(탭 이름으로 쓰고, 다시 실행할 때 이 탭을 바꾼다).
    run: Option<String>,
    /// 창에 맞는 크기(칸, 줄)와 그 크기가 된 때.
    fit: Option<((u16, u16), f64)>,
    find: Option<Find>,
}

pub type Matches = Box<dyn Fn(&str) -> Vec<Range<usize>>>;

/// 터미널과 디버그 출력의 찾기 줄. 지금 자리는 그 창이 갖는다(터미널은 고른 글자).
#[derive(Default)]
pub struct Find {
    query: SearchQuery,
    /// 마지막으로 찾은 검색어.
    searched: SearchQuery,
    /// 검색어를 줄 하나에 대 보는 함수. 검색어가 비었거나 틀리면 없다.
    pub matches: Option<Matches>,
    /// 찾은 결과(`3/12`)나 틀린 정규식의 오류.
    note: String,
    pub focus: bool,
}

#[derive(Default)]
pub struct TerminalPanel {
    /// 이번 실행에서 셸을 띄운 적이 있는지. 창을 처음 그릴 때 하나 띄운다.
    started: bool,
    tabs: Vec<Tab>,
    active: usize,
    next_number: usize,
    focus: bool,
    /// 이번 프레임에 화면이 키보드 포커스를 가졌는지(앱이 단축키를 거를 때 다음 프레임에 본다).
    focused: bool,
    /// 이번 프레임에 [`FIND`]를 이 창이 받는지(앱이 에디터의 찾기로 가로채지 않게 다음 프레임에 본다).
    takes_find: bool,
    error: Option<String>,
    /// 끌어서 고르기 시작한 칸(줄, 열).
    drag_from: Option<(usize, usize)>,
    /// 줄 단위로 바꾸고 남은 스크롤 양.
    scroll_rest: f32,
}

impl Drop for TerminalPanel {
    /// 앱이 끝날 때 셸을 남기지 않는다.
    fn drop(&mut self) {
        self.tabs.clear();
        ferrite_term::wait_closing();
    }
}

impl TerminalPanel {
    #[cfg(test)]
    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// 보이는 터미널의 크기(칸, 줄).
    #[cfg(test)]
    pub fn size(&self) -> (usize, usize) {
        self.tabs[self.active].terminal.size()
    }

    /// 보이는 터미널이 대체 화면(vim 등)인지.
    #[cfg(test)]
    pub fn alt_screen(&self) -> bool {
        self.tabs[self.active].terminal.alt_screen()
    }

    /// 보이는 터미널에서 고른 글자.
    #[cfg(test)]
    pub fn selection(&self) -> Option<String> {
        self.tabs[self.active].terminal.selection_text()
    }

    /// 시험이 실패했을 때 남길 상태.
    #[cfg(test)]
    pub fn describe(&self) -> String {
        let exited = self.tabs.get(self.active).map(|t| t.terminal.exited());
        format!(
            "탭 {}개, 오류 {:?}, 셸 종료 {exited:?}",
            self.tabs.len(),
            self.error
        )
    }

    /// 지난 프레임에 화면이 키보드 포커스를 가졌는지(읽으면 지운다).
    pub fn take_focused(&mut self) -> bool {
        std::mem::take(&mut self.focused)
    }

    /// 지난 프레임에 [`FIND`]를 이 창이 받았는지(읽으면 지운다).
    pub fn take_takes_find(&mut self) -> bool {
        std::mem::take(&mut self.takes_find)
    }

    /// 다음에 그릴 때 화면에 키보드 포커스를 준다.
    pub fn request_focus(&mut self) {
        self.focus = true;
    }

    fn new_tab(&mut self, cwd: Option<&Path>, ctx: &egui::Context) {
        let working_directory = cwd
            .map(Path::to_path_buf)
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        let options = Options {
            working_directory,
            ..Default::default()
        };
        self.spawn(options, None, ctx);
    }

    /// 실행 구성을 새 탭에서 돌린다. 같은 구성의 이전 탭은 닫는다(아직 돌고 있으면 끝난다).
    pub fn run(&mut self, config: &RunConfig, root: &Path, ctx: &egui::Context) {
        self.tabs
            .retain(|t| t.run.as_deref() != Some(config.name.as_str()));
        self.drag_from = None;
        // 이 탭이 첫 탭이어도 기본 셸을 따로 띄우지 않는다.
        self.started = true;
        let options = Options {
            working_directory: config.working_directory(root),
            command: Some(config.command.clone()),
            env: config.env.clone().into_iter().collect(),
            ..Default::default()
        };
        self.spawn(options, Some(config.name.clone()), ctx);
    }

    fn spawn(&mut self, options: Options, run: Option<String>, ctx: &egui::Context) {
        let wake = ctx.clone();
        let options = Options {
            columns: INITIAL.0,
            lines: INITIAL.1,
            ..options
        };
        let dir = options.working_directory.clone();
        match Terminal::spawn(&options, move || wake.request_repaint()) {
            Ok(terminal) => {
                self.next_number += 1;
                self.tabs.push(Tab {
                    terminal,
                    number: self.next_number,
                    dir,
                    run,
                    fit: None,
                    find: None,
                });
                self.active = self.tabs.len() - 1;
                self.error = None;
                self.focus = true;
            }
            Err(e) => {
                let what = run.as_deref().unwrap_or("셸");
                self.error = Some(format!("띄우지 못했습니다({what}): {e}"));
                self.active = self.active.min(self.tabs.len().saturating_sub(1));
            }
        }
    }

    /// 터미널 창을 그린다. 창을 닫아도(숨겨도) 셸은 그대로 둔다. Ctrl+클릭한 소스 자리와 그 기준 폴더를 돌려준다.
    pub fn ui(&mut self, ui: &mut egui::Ui, cwd: Option<&Path>) -> Option<(Frame, PathBuf)> {
        let ctx = ui.ctx().clone();
        // 저장된 배치로 처음부터 열려 있어도 같다. 탭을 모두 닫은 뒤에는 "+"로 띄운다.
        if !std::mem::replace(&mut self.started, true) {
            self.new_tab(cwd, &ctx);
        }
        for tab in &mut self.tabs {
            tab.terminal.poll();
        }
        self.tabs_ui(ui, cwd, &ctx);
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if self.active < self.tabs.len() {
            self.screen_ui(ui)
        } else {
            None
        }
    }

    fn tabs_ui(&mut self, ui: &mut egui::Ui, cwd: Option<&Path>, ctx: &egui::Context) {
        let mut close = None;
        ui.horizontal(|ui| {
            for (i, tab) in self.tabs.iter().enumerate() {
                let title = tab_title(tab);
                if ui.selectable_label(i == self.active, &title).clicked() {
                    self.active = i;
                    self.focus = true;
                }
                if ui
                    .small_button("×")
                    .on_hover_text(format!("{title} 닫기(셸을 끝낸다)"))
                    .clicked()
                {
                    close = Some(i);
                }
            }
            if ui.small_button("+").on_hover_text("새 터미널").clicked() {
                self.new_tab(cwd, ctx);
            }
        });
        if let Some(i) = close {
            self.tabs.remove(i);
            self.active = self.active.min(self.tabs.len().saturating_sub(1));
            self.drag_from = None;
        }
    }

    fn screen_ui(&mut self, ui: &mut egui::Ui) -> Option<(Frame, PathBuf)> {
        let font = egui::TextStyle::Monospace.resolve(ui.style());
        let (cell_width, cell_height) =
            ui.fonts_mut(|f| (f.glyph_width(&font, 'M'), f.row_height(&font)));
        let size = ui.available_size().max(Vec2::splat(cell_height * 2.0));
        let (rect, response) = ui.allocate_exact_size(size, Sense::click_and_drag());
        let id = response.id;
        let tab = &mut self.tabs[self.active];
        let columns = (rect.width() / cell_width).floor().max(2.0) as u16;
        let lines = (rect.height() / cell_height).floor().max(1.0) as u16;
        // 창을 끄는 동안 잇달아 바꾸면 ConPTY가 앞 크기로 그린 화면이 다음 크기의 화면에 와서 줄이 겹친다.
        let (size, now) = ((columns, lines), ui.input(|i| i.time));
        let since = match tab.fit {
            Some((fit, since)) if fit == size => since,
            Some(_) => now,
            None => f64::NEG_INFINITY,
        };
        tab.fit = Some((size, since));
        let wait = since + SETTLE - now;
        if wait > 0.0 {
            ui.request_repaint_after(Duration::from_secs_f64(wait));
        } else {
            tab.terminal.resize(columns, lines);
        }

        let mut find_picked = false;
        let menu = response.context_menu(|ui| {
            let mut item = |ui: &mut egui::Ui, enabled, label, key| {
                let key = ui.ctx().format_shortcut(&key);
                let button = egui::Button::new(label).shortcut_text(key);
                let clicked = ui.add_enabled(enabled, button).clicked();
                // 항목을 누르면 화면이 포커스를 잃는다. 돌려줘야 붙여넣은 글과 이어서 치는 글이 셸로 간다.
                self.focus |= clicked;
                clicked
            };
            let selected = tab.terminal.selection_text().is_some();
            if item(ui, selected, "복사", COPY) {
                copy_selection(ui, &tab.terminal);
            }
            // 클립보드의 글은 다음 프레임에 `Event::Paste`로 온다.
            if item(ui, true, "붙여넣기", PASTE) {
                ui.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
            }
            find_picked = item(ui, !tab.terminal.alt_screen(), "찾기", FIND);
            if let Some(text) = tab.terminal.selection_text() {
                self.focus |= crate::sql_console::log_sql_item(ui, &text);
            }
        });
        if menu.is_some() {
            // 메뉴를 닫는 Esc가 셸에도 가면 PowerShell이 치던 명령을 지운다.
            ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        }
        if std::mem::take(&mut self.focus) || response.clicked() || response.secondary_clicked() {
            response.request_focus();
        }
        let cell_at = |pos: Pos2| {
            let offset = pos - rect.min;
            (
                (offset.y / cell_height).max(0.0) as usize,
                (offset.x / cell_width).max(0.0) as usize,
            )
        };
        // 조금 움직인 뒤에야 끌기로 치므로, 지금 자리가 아니라 누른 자리에서 고른다.
        if response.drag_started()
            && let Some(pos) = ui.input(|i| i.pointer.press_origin())
        {
            self.drag_from = Some(cell_at(pos));
        }
        // 오른쪽 단추로 끌리면 메뉴로 복사하려던 글자가 풀린다.
        if response.dragged_by(PointerButton::Primary)
            && let (Some(from), Some(pos)) = (self.drag_from, response.interact_pointer_pos())
        {
            tab.terminal.select(from, cell_at(pos));
        }
        if response.clicked()
            && let Some(pos) = response.interact_pointer_pos()
        {
            if response.triple_clicked() {
                tab.terminal.select_line(cell_at(pos));
            } else if response.double_clicked() {
                tab.terminal.select_word(cell_at(pos));
            } else {
                tab.terminal.clear_selection();
            }
        }
        if response.hovered() {
            self.scroll_rest += ui.input(|i| i.smooth_scroll_delta.y);
            let lines = (self.scroll_rest / cell_height).trunc();
            if lines != 0.0 {
                self.scroll_rest -= lines * cell_height;
                tab.terminal.scroll(lines as i32);
            }
        }
        let focused = response.has_focus();
        self.focused = focused;
        let field = id.with("find");
        // vim·less 같은 프로그램은 이 키로 다음 쪽을 본다.
        self.takes_find = !tab.terminal.alt_screen()
            && (focused || tab.find.is_some() && ui.memory(|m| m.has_focus(field)));
        if find_picked || self.takes_find && ui.input_mut(|i| i.consume_shortcut(&FIND)) {
            let find = tab.find.get_or_insert_default();
            // 끌어서 고른 글자가 한 줄이면 그것을 찾는다.
            if focused
                && let Some(text) = tab.terminal.selection_text()
                && !text.contains('\n')
            {
                find.fill(text);
            }
            find.focus = true;
        }
        if focused {
            send_input(ui, id, &tab.terminal);
        }
        if let Some(find) = &mut tab.find
            && find.ui(
                ui,
                field,
                rect,
                cell_height,
                "터미널에서 찾기",
                |matches, step, covered| match matches {
                    Some(matches) => tab.terminal.find(matches, step, covered),
                    None => {
                        tab.terminal.clear_selection();
                        None
                    }
                },
            )
        {
            tab.find = None;
            // 남겨 두면 Ctrl+C가 돌던 명령을 멈추지 않고 복사한다.
            tab.terminal.clear_selection();
            self.focus = true;
        }

        let mut snapshot = tab.terminal.snapshot();
        if let Some(matches) = tab.find.as_ref().and_then(|f| f.matches.as_ref()) {
            snapshot.mark(matches);
        }
        let geometry = Geometry {
            origin: rect.min,
            cell: Vec2::new(cell_width, cell_height),
            font,
        };
        paint(ui, rect, &snapshot, &geometry, focused);
        let link = (response.contains_pointer() && crate::editor_view::click_modifiers(ui).command)
            .then(|| response.interact_pointer_pos().or(response.hover_pos()))
            .flatten()
            .and_then(|pos| link_at(&snapshot, cell_at(pos)));
        if let Some((cells, _)) = &link {
            ui.set_cursor_icon(egui::CursorIcon::PointingHand);
            let stroke = Stroke::new(1.0, ui.visuals().hyperlink_color);
            for &(line, column) in cells {
                let width = if snapshot.line(line)[column].wide {
                    2
                } else {
                    1
                };
                let r = geometry.cell_rect(line, column, width);
                ui.painter_at(rect).line_segment(
                    [r.left_bottom() - Vec2::Y, r.right_bottom() - Vec2::Y],
                    stroke,
                );
            }
        }
        if let Some(code) = tab.terminal.exited() {
            let code = code.map(|c| format!("(코드 {c})")).unwrap_or_default();
            let note = if tab.run.is_some() {
                format!("[실행이 끝났습니다{code}. Ctrl+F5로 다시 실행하거나 탭을 닫으세요]")
            } else {
                format!("[셸이 끝났습니다{code}. 탭을 닫거나 새 탭을 여세요]")
            };
            ui.painter().text(
                rect.left_bottom() + Vec2::new(4.0, -4.0),
                egui::Align2::LEFT_BOTTOM,
                note,
                geometry.font.clone(),
                ui.visuals().warn_fg_color,
            );
        }
        if focused && let Some((line, column)) = snapshot.cursor {
            let to_global = ui
                .ctx()
                .layer_transform_to_global(ui.layer_id())
                .unwrap_or_default();
            let cursor = geometry.cell_rect(line, column, 1);
            ui.output_mut(|o| {
                o.ime = Some(egui::output::IMEOutput {
                    purpose: egui::IMEPurpose::Terminal,
                    rect: to_global * rect,
                    cursor_rect: to_global * cursor,
                    should_interrupt_composition: false,
                });
            });
        }
        // 화면 읽기 프로그램(과 시험)이 화면 글자를 읽도록 터미널 역할과 내용을 알린다.
        let label = tab_title(tab);
        response.widget_info(|| egui::WidgetInfo {
            current_text_value: Some(snapshot.text()),
            ..egui::WidgetInfo::labeled(egui::accesskit::Role::Terminal, true, &label)
        });
        let (_, frame) = link.filter(|_| response.clicked())?;
        Some((frame, tab.dir.clone()))
    }
}

impl Find {
    /// 고른 글자를 검색어로 넣는다. 같은 검색어여도 다시 찾는다.
    pub fn fill(&mut self, text: String) {
        self.query.pattern = text;
        self.searched = SearchQuery::default();
    }

    /// 찾기 줄을 화면 오른쪽 위에 띄운다. 자리를 따로 내면 터미널 높이가 바뀌어 셸이 화면을 다시 그린다. 닫으면 true.
    ///
    /// `search`는 찾아서 그리로 옮기고 (몇 번째, 모두 몇 개)를 돌려준다. 검색어를 지우면 `None`을 받는다. 마지막
    /// 인자는 찾기 줄이 가린 윗줄 수다.
    pub fn ui(
        &mut self,
        ui: &egui::Ui,
        id: egui::Id,
        screen: Rect,
        row: f32,
        hint: &str,
        search: impl FnOnce(Option<&Matches>, Step, usize) -> Option<(usize, usize)>,
    ) -> bool {
        let (mut step, mut close) = (None, false);
        let bar = egui::Area::new(id.with("area"))
            .fixed_pos(screen.right_top() + Vec2::new(-4.0, 4.0))
            .pivot(egui::Align2::RIGHT_TOP)
            .constrain_to(screen)
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        // 줄은 오른쪽에 붙어 있다. 길이가 바뀌는 글을 맨 앞에 둬야 누르던 단추가 밀리지 않는다.
                        let note = egui::RichText::new(&self.note);
                        ui.label(if self.matches.is_some() {
                            note
                        } else {
                            note.color(ui.visuals().error_fg_color)
                        });
                        let field = ui.add(
                            egui::TextEdit::singleline(&mut self.query.pattern)
                                .id(id)
                                // 좁은 터미널에서도 단추와 함께 들어가게 줄인다.
                                .desired_width((screen.width() - 270.0).clamp(60.0, 180.0))
                                .hint_text(hint),
                        );
                        if std::mem::take(&mut self.focus) {
                            field.request_focus();
                        }
                        if field.lost_focus() {
                            let (enter, escape, shift) = ui.input(|i| {
                                let pressed = |key| i.key_pressed(key);
                                (pressed(Key::Enter), pressed(Key::Escape), i.modifiers.shift)
                            });
                            if enter {
                                step = Some(if shift { Step::Down } else { Step::Up });
                            }
                            close = escape;
                        }
                        ui.toggle_value(&mut self.query.case_sensitive, "Aa")
                            .on_hover_text("대소문자 구분");
                        ui.toggle_value(&mut self.query.regex, ".*")
                            .on_hover_text("정규식");
                        if ui.button("↑").on_hover_text("위로 (Enter)").clicked() {
                            step = Some(Step::Up);
                        }
                        let down = ui.button("↓").on_hover_text("아래로 (Shift+Enter)");
                        if down.clicked() {
                            step = Some(Step::Down);
                        }
                        close |= ui.button("×").on_hover_text("찾기 닫기 (Esc)").clicked();
                    });
                });
            });
        if self.query != self.searched {
            self.searched = self.query.clone();
            self.matches = None;
            self.note.clear();
            step = Some(Step::Near);
            if !self.query.pattern.is_empty() {
                match self.query.compile() {
                    Ok(regex) => {
                        self.matches = Some(Box::new(move |text| {
                            let found = regex.find_iter(text).map(|m| m.range());
                            found.filter(|range| !range.is_empty()).collect()
                        }));
                    }
                    Err(e) => {
                        let reason = e.lines().last().unwrap_or(&e);
                        self.note = format!("정규식 오류: {reason}");
                    }
                }
            }
        }
        if step.is_some() {
            // Enter나 단추를 누르면 입력칸이 포커스를 잃는다. 다시 잡아 이어서 찾게 한다.
            self.focus = true;
            ui.ctx().request_repaint();
        }
        let covered = ((bar.response.rect.bottom() - screen.top()) / row).ceil() as usize;
        match (step, &self.matches) {
            (Some(step), Some(matches)) => {
                self.note = match search(Some(matches), step, covered) {
                    Some((i, total)) => format!("{i}/{total}"),
                    None => "결과 없음".to_owned(),
                };
            }
            (Some(step), None) if self.query.pattern.is_empty() => {
                search(None, step, covered);
            }
            _ => {}
        }
        close
    }
}

/// 화면의 `at`(줄, 열)에 적힌 소스 자리와 그 글자들의 칸.
fn link_at(snapshot: &Snapshot, at: Spot) -> Option<(Vec<Spot>, Frame)> {
    let (text, places) = snapshot.whole_line(at.0);
    console_link::links(&text)
        .into_iter()
        .find_map(|(range, frame)| {
            let cells: Vec<_> = places
                .iter()
                .filter(|(byte, _)| range.contains(byte))
                .map(|&(_, cell)| cell)
                .collect();
            let hit = cells.iter().any(|&(line, column)| {
                let width = if snapshot.line(line)[column].wide {
                    2
                } else {
                    1
                };
                line == at.0 && (column..column + width).contains(&at.1)
            });
            hit.then_some((cells, frame))
        })
}

fn tab_title(tab: &Tab) -> String {
    let title = tab.run.as_deref().unwrap_or(tab.terminal.title()).trim();
    if title.is_empty() {
        format!("터미널 {}", tab.number)
    } else if title.chars().count() > TITLE_CHARS {
        format!("{}…", title.chars().take(TITLE_CHARS).collect::<String>())
    } else {
        title.to_owned()
    }
}

/// 고른 글자를 복사하고 푼다. 고른 것이 없으면 false.
fn copy_selection(ui: &egui::Ui, terminal: &Terminal) -> bool {
    let Some(text) = terminal.selection_text() else {
        return false;
    };
    ui.copy_text(text);
    terminal.clear_selection();
    true
}

/// 포커스가 있을 때 키·글자를 셸로 보낸다. Tab·방향키·Esc도 터미널이 받는다.
fn send_input(ui: &egui::Ui, id: egui::Id, terminal: &Terminal) {
    let filter = EventFilter {
        tab: true,
        horizontal_arrows: true,
        vertical_arrows: true,
        escape: true,
    };
    ui.memory_mut(|m| m.set_focus_lock_filter(id, filter));
    for event in ui.input(|i| i.filtered_events(&filter)) {
        match event {
            Event::Text(text) | Event::Ime(ImeEvent::Commit(text)) if !text.is_empty() => {
                terminal.write(text.into_bytes());
            }
            Event::Paste(text) => terminal.paste(&text),
            // Windows·Linux의 Ctrl+C는 복사 이벤트로 온다: 고른 글자가 있으면 복사, 없으면 인터럽트.
            Event::Copy => {
                if !copy_selection(ui, terminal) {
                    terminal.write(&b"\x03"[..]);
                }
            }
            Event::Cut => terminal.write(&b"\x18"[..]),
            Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => {
                // 복사·붙여넣기·잘라내기 키는 위의 이벤트로 따로 온다.
                if modifiers.command && matches!(key, Key::C | Key::V | Key::X) {
                    continue;
                }
                let mods = Mods {
                    ctrl: modifiers.ctrl,
                    alt: modifiers.alt,
                    shift: modifiers.shift,
                };
                if let Some(key) = terminal_key(key)
                    && let Some(bytes) = ferrite_term::key_bytes(key, mods, terminal.app_cursor())
                {
                    terminal.write(bytes);
                }
            }
            _ => {}
        }
    }
}

fn terminal_key(key: Key) -> Option<ferrite_term::Key> {
    use ferrite_term::Key as T;
    Some(match key {
        Key::Enter => T::Enter,
        Key::Backspace => T::Backspace,
        Key::Tab => T::Tab,
        Key::Escape => T::Escape,
        Key::ArrowUp => T::Up,
        Key::ArrowDown => T::Down,
        Key::ArrowLeft => T::Left,
        Key::ArrowRight => T::Right,
        Key::Home => T::Home,
        Key::End => T::End,
        Key::PageUp => T::PageUp,
        Key::PageDown => T::PageDown,
        Key::Insert => T::Insert,
        Key::Delete => T::Delete,
        Key::Space => T::Char(' '),
        Key::F1 => T::F(1),
        Key::F2 => T::F(2),
        Key::F3 => T::F(3),
        Key::F4 => T::F(4),
        Key::F5 => T::F(5),
        Key::F6 => T::F(6),
        Key::F7 => T::F(7),
        Key::F8 => T::F(8),
        Key::F9 => T::F(9),
        Key::F10 => T::F(10),
        Key::F11 => T::F(11),
        Key::F12 => T::F(12),
        // 글자 키(A, 1, [ 등)는 이름이 한 글자다.
        other => {
            let mut chars = other.symbol_or_name().chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            T::Char(c.to_ascii_lowercase())
        }
    })
}

struct Geometry {
    origin: Pos2,
    cell: Vec2,
    font: FontId,
}

impl Geometry {
    fn cell_rect(&self, line: usize, column: usize, width: usize) -> Rect {
        Rect::from_min_size(
            self.origin + Vec2::new(column as f32 * self.cell.x, line as f32 * self.cell.y),
            Vec2::new(width as f32 * self.cell.x, self.cell.y),
        )
    }
}

fn color(paint: Paint, foreground: Color32, background: Color32) -> Color32 {
    match paint {
        Paint::Foreground => foreground,
        Paint::Background => background,
        Paint::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
    }
}

/// 글자색을 바탕에 맞춰 고치지 않을 칸: 글이 아니라 그림인 선·블록 글자(진행 막대, 표의 테두리)와, 프로그램이 글자와
/// 바탕을 같은 색으로 해 숨긴 글.
fn keeps_color(cell: &Cell) -> bool {
    cell.fg == cell.bg || matches!(cell.c, '\u{2500}'..='\u{259f}' | '\u{e0a0}'..='\u{e0d7}')
}

/// 배경, 글자, 밑줄, 커서 순으로 그린다. ASCII 글자는 같은 색끼리 이어 한 번에 그리고, 한글 같은
/// 넓은 글자는 칸 위치가 어긋나지 않게 하나씩 그린다.
fn paint(ui: &egui::Ui, rect: Rect, snapshot: &Snapshot, geometry: &Geometry, focused: bool) {
    let visuals = ui.visuals();
    let (foreground, background) = (visuals.text_color(), visuals.extreme_bg_color);
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, background);
    let fill = |cell: &Cell| {
        if cell.selected {
            visuals.selection.bg_fill
        } else if cell.found {
            color(cell.bg, foreground, background).blend(crate::editor_view::match_fill())
        } else {
            color(cell.bg, foreground, background)
        }
    };
    // 이웃한 칸은 거의 색이 같다. 같은 짝을 다시 셈하지 않는다.
    let mut last = None;
    let mut text_color = |cell: &Cell| {
        let colors = (color(cell.fg, foreground, background), fill(cell));
        if keeps_color(cell) {
            return colors.0;
        }
        match last {
            Some((known, shown)) if known == colors => shown,
            _ => {
                let shown = crate::theme::readable(colors.0, colors.1);
                last = Some((colors, shown));
                shown
            }
        }
    };
    for line in 0..snapshot.lines {
        let cells = snapshot.line(line);
        for (column, cell) in cells.iter().enumerate() {
            if cell.spacer {
                continue;
            }
            let width = if cell.wide { 2 } else { 1 };
            let fill = fill(cell);
            if fill != background {
                painter.rect_filled(geometry.cell_rect(line, column, width), 0.0, fill);
            }
            if cell.underline {
                let r = geometry.cell_rect(line, column, width);
                painter.line_segment(
                    [r.left_bottom() - Vec2::Y, r.right_bottom() - Vec2::Y],
                    Stroke::new(1.0, text_color(cell)),
                );
            }
        }
        let mut run = String::new();
        let mut run_start = 0;
        let mut run_color = foreground;
        let flush = |run: &mut String, start: usize, color: Color32| {
            if !run.trim().is_empty() {
                painter.text(
                    geometry.cell_rect(line, start, 1).min,
                    egui::Align2::LEFT_TOP,
                    run.as_str(),
                    geometry.font.clone(),
                    color,
                );
            }
            run.clear();
        };
        for (column, cell) in cells.iter().enumerate() {
            if cell.spacer {
                continue;
            }
            let fg = text_color(cell);
            if cell.c.is_ascii() && !cell.wide {
                if run.is_empty() {
                    run_start = column;
                    run_color = fg;
                } else if fg != run_color {
                    flush(&mut run, run_start, run_color);
                    run_start = column;
                    run_color = fg;
                }
                run.push(cell.c);
            } else {
                flush(&mut run, run_start, run_color);
                // 한글 글리프는 두 칸보다 좁아 왼쪽에 붙이면 글자 사이가 벌어져 보이므로 가운데에 둔다.
                let width = if cell.wide { 2 } else { 1 };
                painter.text(
                    geometry.cell_rect(line, column, width).center_top(),
                    egui::Align2::CENTER_TOP,
                    cell.c,
                    geometry.font.clone(),
                    fg,
                );
            }
        }
        flush(&mut run, run_start, run_color);
    }
    if let Some((line, column)) = snapshot.cursor {
        let wide = snapshot.line(line).get(column).is_some_and(|c| c.wide);
        let r = geometry.cell_rect(line, column, if wide { 2 } else { 1 });
        let stroke = Stroke::new(1.0, foreground);
        use ferrite_term::CursorShape;
        match snapshot.cursor_shape {
            CursorShape::Beam => {
                painter.line_segment(
                    [r.left_top(), r.left_bottom()],
                    Stroke::new(2.0, foreground),
                );
            }
            CursorShape::Underline => {
                painter.line_segment(
                    [r.left_bottom(), r.right_bottom()],
                    Stroke::new(2.0, foreground),
                );
            }
            _ if focused => {
                painter.rect_filled(r, 0.0, foreground.gamma_multiply(0.5));
            }
            _ => {
                painter.rect_stroke(r, 0.0, stroke, egui::StrokeKind::Inside);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 그림_글자와_숨긴_글만_고른_색_그대로_둔다() {
        let white = Paint::Rgb(255, 255, 255);
        let cell = |c, fg, bg| Cell {
            c,
            fg,
            bg,
            ..Cell::default()
        };
        // 밝은 화면에서는 기본 바탕도 흰색이지만 숨기려 한 글이 아니다.
        assert!(!keeps_color(&cell('가', white, Paint::Background)));
        assert!(keeps_color(&cell('a', white, white)));
        assert!(keeps_color(&cell('█', white, Paint::Background)));
        assert!(keeps_color(&cell('─', white, Paint::Background)));
    }
}
