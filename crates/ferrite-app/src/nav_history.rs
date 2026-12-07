//! 보던 자리의 기록(뒤로·앞으로 이동). 옮기는 곳마다 적지 않고, 에디터를 그리기 앞뒤의 자리를 견준다: 에디터 안에서
//! 사람이 옮긴 것(입력·화살표·클릭)은 그리는 동안 바뀌고, 앱이 옮긴 것(정의·참조·검색 결과·디버그·탭)은 그 밖에서 바뀐다.

use std::path::{Path, PathBuf};

use ferrite_core::buffer::Buffer;

/// 한 문서 안에서 이만큼(줄) 넘게 옮겨야 새 자리로 본다. 포맷·이름 바꾸기로 조금 밀린 것은 세지 않는다.
const FAR: usize = 10;
const LIMIT: usize = 100;

/// 그 줄의 글로 옮긴 자리를 찾으려면 이만큼(공백 빼고 글자) 있어야 한다. `}`나 빈 줄은 어디에나 있다.
const ANCHOR: usize = 4;

/// 줄과 칸은 0부터. `text`는 적을 때 그 줄의 글(앞뒤 공백 뺌)로, 그 뒤 위쪽 줄을 고쳐 줄이 밀렸으면 그 글이 있는
/// 가장 가까운 줄로 간다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
    pub text: String,
}

impl Place {
    pub fn of(path: &Path, buffer: &Buffer) -> Place {
        let (line, column) = buffer.pos_to_line_col(buffer.selection().head);
        Place {
            path: path.to_path_buf(),
            line,
            column,
            text: line_text(buffer, line),
        }
    }

    /// 지금 문서에서 이 자리의 줄: 적은 줄의 글이 그대로면 그 줄, 아니면 그 글이 있는 가장 가까운 줄(위아래가
    /// 같으면 위), 없거나 글이 짧으면 적은 줄.
    pub fn line_in(&self, buffer: &Buffer) -> usize {
        let count = buffer.line_count();
        let same = |line: usize| line < count && line_text(buffer, line) == self.text;
        if same(self.line) || self.text.chars().filter(|c| !c.is_whitespace()).count() < ANCHOR {
            return self.line;
        }
        (1..count)
            .flat_map(|d| [self.line.checked_sub(d), Some(self.line + d)])
            .flatten()
            .find(|&line| same(line))
            .unwrap_or(self.line)
    }

    fn near(&self, other: &Place) -> bool {
        self.path == other.path && self.line.abs_diff(other.line) <= FAR
    }
}

#[derive(Default)]
pub struct NavHistory {
    back: Vec<Place>,
    forward: Vec<Place>,
    /// 마지막으로 본 자리.
    here: Option<Place>,
}

impl NavHistory {
    /// 에디터를 그리기 전의 자리. 마지막으로 본 자리와 멀면 앱이 옮긴 것이라 떠난 자리를 적는다.
    pub fn arrive(&mut self, now: Place) {
        if let Some(left) = self.here.replace(now.clone())
            && !left.near(&now)
        {
            push(&mut self.back, left);
            self.forward.clear();
        }
    }

    /// 에디터를 그린 뒤의 자리. 사람이 옮긴 것은 적지 않는다.
    pub fn stay(&mut self, now: Place) {
        self.here = Some(now);
    }

    /// 그 문서의 탭을 닫았다. 닫은 자리를 떠난 자리로 적지 않는다(뒤로 가면 다시 열린다).
    pub fn closed(&mut self, path: &Path) {
        self.here.take_if(|here| here.path == path);
    }

    /// 갈 자리. 지금 자리와 가깝거나 파일이 없어진 것은 건너뛴다. 지금 자리는 반대쪽에 적는다.
    pub fn go(&mut self, back: bool) -> Option<Place> {
        let (from, to) = match back {
            true => (&mut self.back, &mut self.forward),
            false => (&mut self.forward, &mut self.back),
        };
        while let Some(place) = from.pop() {
            if self.here.as_ref().is_some_and(|here| here.near(&place)) || !place.path.is_file() {
                continue;
            }
            if let Some(left) = self.here.replace(place.clone()) {
                push(to, left);
            }
            return Some(place);
        }
        None
    }
}

fn line_text(buffer: &Buffer, line: usize) -> String {
    buffer.rope().line(line).to_string().trim().to_owned()
}

fn push(places: &mut Vec<Place>, place: Place) {
    places.pop_if(|last| last.near(&place));
    places.push(place);
    if places.len() > LIMIT {
        places.remove(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 앱이_옮긴_자리만_적고_앞뒤로_오간다() {
        let dir = std::env::temp_dir().join(format!("ferrite-nav-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let [a, b, gone] = ["a", "b", "gone"].map(|name| {
            std::fs::write(dir.join(name), "").unwrap();
            dir.join(name)
        });
        let at = |path: &PathBuf, line| Place {
            path: path.clone(),
            line,
            column: 2,
            text: String::new(),
        };
        let mut history = NavHistory::default();
        assert_eq!(history.go(true), None);
        history.arrive(at(&a, 0));
        // 사람이 멀리 옮긴 것과 앱이 조금 옮긴 것은 적지 않는다.
        history.stay(at(&a, 50));
        history.arrive(at(&a, 55));
        // 같은 문서의 먼 곳, 다른 문서, 곧 없어질 문서로.
        history.arrive(at(&a, 200));
        history.arrive(at(&gone, 1));
        history.arrive(at(&b, 3));
        history.stay(at(&b, 30));
        std::fs::remove_file(&gone).unwrap();
        assert_eq!(
            history.go(true),
            Some(at(&a, 200)),
            "없어진 파일은 건너뛴다"
        );
        // 옮긴 뒤 그리면 새로 적지 않는다.
        history.arrive(at(&a, 200));
        assert_eq!(history.go(true), Some(at(&a, 55)));
        assert_eq!(history.go(true), None);
        assert_eq!(history.go(false), Some(at(&a, 200)));
        assert_eq!(history.go(false), Some(at(&b, 30)), "떠난 자리로 돌아온다");
        assert_eq!(history.go(false), None);
        // 뒤로 간 뒤 새로 옮기면 앞은 지운다.
        history.go(true);
        history.arrive(at(&b, 90));
        assert_eq!(history.go(false), None);
        // 닫은 탭은 떠난 자리가 아니다.
        history.closed(&b);
        history.arrive(at(&a, 400));
        assert_eq!(history.go(true), Some(at(&a, 200)));
        for i in 0..300 {
            history.arrive(at(&a, i * 20));
        }
        assert_eq!(history.back.len(), LIMIT);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn 위쪽_줄을_고쳐도_적은_줄의_글을_따라간다() {
        let mut buffer = Buffer::new("a\nfn list() {\n}\nfn save() {\n}\n");
        let now = std::time::Instant::now();
        buffer.move_to(buffer.line_col_to_pos(3, 3), false);
        let place = Place::of(Path::new("a.rs"), &buffer);
        assert_eq!((place.line, place.text.as_str()), (3, "fn save() {"));
        // 위에 두 줄을 더하면 두 줄 아래로.
        buffer.move_to(0, false);
        buffer.insert("x\ny\n", now);
        assert_eq!(place.line_in(&buffer), 5);
        // 그 줄을 지우면 적은 줄 그대로. 짧은 글(`}`)은 찾지 않는다.
        let gone = Buffer::new("a\nb\nc\nd\n");
        assert_eq!(place.line_in(&gone), 3);
        let brace = Place {
            text: "}".into(),
            line: 1,
            ..place.clone()
        };
        assert_eq!(brace.line_in(&buffer), 1);
        // 같은 글이 여럿이면 적은 줄에 가까운 것(같으면 위).
        let twice = Buffer::new("fn save() {\nb\nc\nd\nfn save() {\n");
        let middle = Place { line: 2, ..place };
        assert_eq!(middle.line_in(&twice), 0);
    }
}
