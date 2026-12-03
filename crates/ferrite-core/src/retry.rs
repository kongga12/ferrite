//! 잠깐의 서버 오류로 실패한 내려받기를 기다렸다 다시 한다. 언어 서버·템플릿·SchemaStore 목록 받기(ferrite-lsp),
//! 앱 업데이트(ferrite-update), 취약점 조회(`vuln::osv`)가 함께 쓴다.

use std::io;
use std::time::Duration;

/// 다시 하기 전에 기다리는 시간(차례로, 다 쓰면 실패).
pub const DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];

/// `work`를 하고, 잠깐의 서버 오류면 `delays`만큼 차례로 기다려 처음부터 다시 한다. 기다리는 동안 이 스레드가
/// 멈추므로 UI 스레드가 아닌 곳에서 부른다.
pub fn run<T>(
    delays: &[Duration],
    mut work: impl FnMut() -> Result<T, ureq::Error>,
) -> Result<T, ureq::Error> {
    let mut delays = delays.iter();
    loop {
        let error = match work() {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        match delays.next().filter(|_| is_transient(&error)) {
            Some(delay) => std::thread::sleep(*delay),
            None => return Err(error),
        }
    }
}

/// 다시 받으면 될 만한 오류인지: 서버가 바쁘거나(408·429) 고장 났거나(5xx, GitHub 릴리스가 가끔 504를 준다) 받는
/// 중에 연결이 끊겼을 때. 인터넷이 없거나(이름을 못 찾음·연결 거부) 인증서를 못 믿거나 시간이 다 된 것은 기다려도
/// 같거나 너무 오래 걸려 바로 알린다.
fn is_transient(error: &ureq::Error) -> bool {
    match error {
        ureq::Error::StatusCode(code) => matches!(code, 408 | 429 | 500..=599),
        ureq::Error::Io(e) => matches!(
            e.kind(),
            io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::UnexpectedEof
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 늘 같은 오류로 실패하는 일을 몇 번 하는지.
    fn attempts(error: impl Fn() -> ureq::Error) -> usize {
        let mut count = 0;
        let result: Result<(), _> = run(&[Duration::ZERO; 3], || {
            count += 1;
            Err(error())
        });
        assert!(result.is_err());
        count
    }

    #[test]
    fn 잠깐의_서버_오류와_끊김만_정한_횟수까지_다시_한다() {
        for code in [408, 429, 500, 503, 504] {
            assert_eq!(attempts(|| ureq::Error::StatusCode(code)), 4, "{code}");
        }
        for code in [403, 404] {
            assert_eq!(attempts(|| ureq::Error::StatusCode(code)), 1, "{code}");
        }
        let io = |kind: io::ErrorKind| attempts(|| ureq::Error::Io(kind.into()));
        assert_eq!(io(io::ErrorKind::ConnectionReset), 4);
        // 인터넷이 없을 때의 오류와 시간 초과는 기다리지 않는다.
        assert_eq!(io(io::ErrorKind::ConnectionRefused), 1);
        assert_eq!(attempts(|| ureq::Error::HostNotFound), 1);

        let mut count = 0;
        let value = run(&[Duration::ZERO; 3], || {
            count += 1;
            if count < 3 {
                Err(ureq::Error::StatusCode(504))
            } else {
                Ok(count)
            }
        });
        assert_eq!(value.unwrap(), 3, "되면 거기서 멈춘다");
    }
}
