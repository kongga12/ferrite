//! 화면 색(egui 기본값을 읽기 쉽게 고친 것), 구문 강조 색과 에디터 연결.

use std::ops::Range;

use eframe::egui::{self, Color32, Visuals};
use ferrite_core::buffer::Buffer;
use ferrite_core::syntax::{Highlight, Syntax};

use crate::editor_view::{LineStyles, Styler};

/// egui의 기본 색은 흐린 글·오류·경고가 바탕과 잘 갈리지 않는다(대비 2.7~4.3). 설명·단축키·상태를 흐린 글로 많이
/// 보이므로, 작은 글도 읽히는 대비(WCAG AA, 4.5)가 되게 고친다.
pub fn apply(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| adjust(&mut style.visuals));
}

fn adjust(visuals: &mut Visuals) {
    let (text, weak, warn, error) = if visuals.dark_mode {
        (
            Color32::from_gray(180),
            Color32::from_gray(140),
            Color32::from_rgb(0xff, 0x8f, 0x00),
            Color32::from_rgb(0xff, 0x7b, 0x72),
        )
    } else {
        (
            Color32::from_gray(80),
            Color32::from_gray(108),
            Color32::from_rgb(0xa8, 0x50, 0x00),
            Color32::from_rgb(0xcf, 0x22, 0x2e),
        )
    };
    visuals.widgets.noninteractive.fg_stroke.color = text;
    visuals.weak_text_color = Some(weak);
    visuals.warn_fg_color = warn;
    visuals.error_fg_color = error;
    visuals.hyperlink_color = info(visuals);
}

/// Windows 제목 표시줄의 바탕을 앱 테마에 맞추는 일의 단계.
///
/// Windows 11은 창이 처음 보이기 전에 건 제목 표시줄 테마를 글자에만 쓰고 바탕은 시스템 테마로 두기도 한다(흰 바탕에
/// 흰 글자라 창 이름도 닫기 단추도 보이지 않는다). 창이 보인 뒤 반대로 바꿨다가 되돌리면 바탕까지 맞는다. 바로
/// 되돌리면 합쳐져 아무 일도 하지 않으므로 잠깐 사이를 둔다.
#[derive(Default)]
pub struct TitleBar {
    sent: usize,
}

impl TitleBar {
    /// 앱이 켜진 뒤 반대 테마를 거는 때와 되돌리는 때(초).
    const AT: [f64; 2] = [0.5, 0.65];

    /// 프레임마다 부른다. 앱 테마를 시스템과 따로 정했을 때만, 켜진 뒤 한 번 일한다.
    pub fn tick(&mut self, ctx: &egui::Context) {
        let Some(at) = Self::AT.get(self.sent).filter(|_| cfg!(windows)) else {
            return;
        };
        let (theme, other) = match ctx.options(|o| o.theme_preference) {
            egui::ThemePreference::System => return,
            egui::ThemePreference::Dark => (egui::SystemTheme::Dark, egui::SystemTheme::Light),
            egui::ThemePreference::Light => (egui::SystemTheme::Light, egui::SystemTheme::Dark),
        };
        let left = at - ctx.input(|i| i.time);
        if left > 0.0 {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(left));
            return;
        }
        let next = [other, theme][self.sent];
        ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(next));
        self.sent += 1;
        ctx.request_repaint_after(std::time::Duration::from_millis(150));
    }
}

/// 작은 글이 바탕과 갈리는 대비(WCAG AA).
const READABLE: f32 = 4.5;

/// WCAG의 대비(1~21).
fn contrast(a: Color32, b: Color32) -> f32 {
    let luminance = |c: Color32| {
        let [r, g, b, _] = egui::Rgba::from(c).to_array();
        0.2126 * r + 0.7152 * g + 0.0722 * b
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// 프로그램이 고른 글자색(터미널)이 바탕과 갈리지 않으면 읽힐 때까지 검정이나 흰색 쪽으로 옮긴다. 색은 어두운 바탕을
/// 보고 고른 것이 많아 밝은 화면에서 노랑·초록이 보이지 않는다.
pub fn readable(text: Color32, back: Color32) -> Color32 {
    if contrast(text, back) >= READABLE {
        return text;
    }
    let toward = if contrast(Color32::BLACK, back) > contrast(Color32::WHITE, back) {
        Color32::BLACK
    } else {
        Color32::WHITE
    };
    (1..10)
        .map(|step| text.lerp_to_gamma(toward, step as f32 / 10.0))
        .find(|color| contrast(*color, back) >= READABLE)
        .unwrap_or(toward)
}

/// 통과한 테스트·성공한 응답·더한 줄. 실패·지운 줄은 `error_fg_color`를 쓴다.
pub fn passed(visuals: &Visuals) -> Color32 {
    if visuals.dark_mode {
        Color32::from_rgb(0x7e, 0xe7, 0x87)
    } else {
        Color32::from_rgb(0x1a, 0x7f, 0x37)
    }
}

/// 참고 진단, diff의 자리 줄.
pub fn info(visuals: &Visuals) -> Color32 {
    if visuals.dark_mode {
        Color32::from_rgb(0x58, 0xa6, 0xff)
    } else {
        Color32::from_rgb(0x1a, 0x66, 0xcc)
    }
}

pub fn highlight_color(kind: Highlight, dark: bool) -> Color32 {
    let hex = match (kind, dark) {
        (Highlight::Keyword, true) => 0xCC7832,
        (Highlight::Keyword, false) => 0x0033B3,
        (Highlight::String, true) => 0x6A8759,
        (Highlight::String, false) => 0x067D17,
        (Highlight::Comment, true) => 0x808080,
        (Highlight::Comment, false) => 0x8C8C8C,
        (Highlight::Function, true) => 0xFFC66D,
        (Highlight::Function, false) => 0x00627A,
        (Highlight::Type, true) => 0x4EC9B0,
        (Highlight::Type, false) => 0x20999D,
        (Highlight::Constant, true) => 0x6897BB,
        (Highlight::Constant, false) => 0x1750EB,
        (Highlight::Property, true) => 0x9876AA,
        (Highlight::Property, false) => 0x871094,
        (Highlight::Tag, true) => 0xE8BF6A,
        (Highlight::Tag, false) => 0x0033B3,
    };
    let [_, r, g, b] = u32::to_be_bytes(hex);
    Color32::from_rgb(r, g, b)
}

impl Styler for ferrite_textmate::TextMateSyntax {
    fn styles(&mut self, buffer: &mut Buffer, lines: Range<usize>, dark: bool) -> LineStyles {
        self.update(buffer);
        colored(self.highlight_lines(buffer.rope(), lines), dark)
    }
}

fn colored(lines: ferrite_core::syntax::LineHighlights, dark: bool) -> LineStyles {
    lines
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|(range, kind)| (range, highlight_color(kind, dark)))
                .collect()
        })
        .collect()
}

impl Styler for Syntax {
    fn styles(&mut self, buffer: &mut Buffer, lines: Range<usize>, dark: bool) -> LineStyles {
        self.update(buffer);
        colored(self.highlight_lines(buffer.rope(), lines), dark)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn 시스템과_다른_테마면_제목_표시줄을_껐다가_되돌린다() {
        use egui::{SystemTheme, ThemePreference, ViewportCommand};
        let sent = |preference: ThemePreference| {
            let ctx = egui::Context::default();
            // egui가 테마를 바꿀 때 스스로 보내는 것은 뺀다.
            ctx.options_mut(|o| o.sync_window_theme = false);
            ctx.set_theme(preference);
            let mut title_bar = TitleBar::default();
            let mut sent = Vec::new();
            for time in [0.0, 0.2, 0.55, 0.6, 0.7, 5.0] {
                let input = egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                };
                let output = ctx.run_ui(input, |ui| title_bar.tick(ui.ctx()));
                for command in &output.viewport_output[&egui::ViewportId::ROOT].commands {
                    if let ViewportCommand::SetTheme(theme) = command {
                        sent.push((time, *theme));
                    }
                }
                output.drop_without_applying_deltas();
            }
            sent
        };
        assert_eq!(
            sent(ThemePreference::Dark),
            [(0.55, SystemTheme::Light), (0.7, SystemTheme::Dark)]
        );
        assert_eq!(
            sent(ThemePreference::Light),
            [(0.55, SystemTheme::Dark), (0.7, SystemTheme::Light)]
        );
        assert_eq!(sent(ThemePreference::System), []);
    }

    #[test]
    fn 프로그램이_고른_글자색은_바탕에서_읽힐_만큼만_옮긴다() {
        let rgb = Color32::from_rgb;
        let (yellow, navy) = (rgb(229, 229, 16), rgb(0, 0, 95));
        let backs = [
            Color32::WHITE,
            Color32::from_gray(10),
            rgb(13, 188, 121),
            rgb(188, 63, 188),
            Color32::from_gray(128),
        ];
        for back in backs {
            for text in [
                yellow,
                navy,
                Color32::WHITE,
                Color32::BLACK,
                rgb(205, 49, 49),
            ] {
                let shown = readable(text, back);
                assert!(contrast(shown, back) >= READABLE, "{text:?} / {back:?}");
            }
        }
        // 이미 읽히면 그대로.
        assert_eq!(readable(yellow, Color32::BLACK), yellow);
        assert_eq!(readable(navy, Color32::WHITE), navy);
        // 색조는 남는다(노랑은 어두운 노랑, 남색은 밝은 남색).
        let [r, g, b, _] = readable(yellow, Color32::WHITE).to_array();
        assert!(r == g && r > b + 50, "{r} {g} {b}");
        let [r, g, b, _] = readable(navy, Color32::BLACK).to_array();
        assert!(r == g && b > r + 20, "{r} {g} {b}");
    }

    #[test]
    fn 흐린_글과_오류_경고_통과_색이_두_바탕에서_읽힌다() {
        for mut visuals in [Visuals::dark(), Visuals::light()] {
            adjust(&mut visuals);
            let colors = [
                ("글", visuals.text_color()),
                ("흐린 글", visuals.weak_text_color()),
                ("경고", visuals.warn_fg_color),
                ("오류", visuals.error_fg_color),
                ("통과", passed(&visuals)),
                ("참고·링크", visuals.hyperlink_color),
            ];
            for (name, color) in colors {
                for back in [visuals.panel_fill, visuals.window_fill] {
                    let contrast = contrast(color, back);
                    assert!(
                        contrast >= READABLE,
                        "{name}({color:?}), 어두운 화면 {}: {contrast}",
                        visuals.dark_mode
                    );
                }
            }
            // 고른 줄 위에서는 고른 글의 색을 쓴다(`quick_open`).
            let selected = contrast(visuals.selection.stroke.color, visuals.selection.bg_fill);
            assert!(selected >= READABLE, "고른 줄: {selected}");
        }
    }
}
