//! 보던 자리의 기록(뒤로·앞으로 이동). 옮기는 곳마다 적지 않고, 에디터를 그리기 앞뒤의 자리를 견준다: 에디터 안에서
//! 사람이 옮긴 것(입력·화살표·클릭)은 그리는 동안 바뀌고, 앱이 옮긴 것(정의·참조·검색 결과·디버그·탭)은 그 밖에서 바뀐다.

use std::path::{Path, PathBuf};

use ferrite_core::buffer::Buffer;

/// 한 문서 안에서 이만큼(줄) 넘게 옮겨야 새 자리로 본다. 포맷·이름 바꾸기로 조금 밀린 것은 세지 않는다.
const FAR: usize = 10;
const LIMIT: usize = 100;

/// 줄과 칸은 0부터.
// ponytail: 적은 뒤 그 위의 줄을 고치면 자리가 그만큼 어긋난다. 거슬리면 문서의 편집을 따라 옮긴다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
}

impl Place {
    pub fn of(path: &Path, buffer: &Buffer) -> Place {
        let (line, column) = buffer.pos_to_line_col(buffer.selection().head);
        Place {
            path: path.to_path_buf(),
            line,
            column,
        }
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
}
