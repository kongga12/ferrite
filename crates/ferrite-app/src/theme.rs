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

    /// WCAG의 대비(1~21).
    fn contrast(a: Color32, b: Color32) -> f32 {
        let luminance = |c: Color32| {
            let [r, g, b, _] = egui::Rgba::from(c).to_array();
            0.2126 * r + 0.7152 * g + 0.0722 * b
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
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
                        contrast >= 4.5,
                        "{name}({color:?}), 어두운 화면 {}: {contrast}",
                        visuals.dark_mode
                    );
                }
            }
            // 고른 줄 위에서는 고른 글의 색을 쓴다(`quick_open`).
            let selected = contrast(visuals.selection.stroke.color, visuals.selection.bg_fill);
            assert!(selected >= 4.5, "고른 줄: {selected}");
        }
    }
}
