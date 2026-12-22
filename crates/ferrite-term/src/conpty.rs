//! ConPTY의 마지막 출력을 받는 PTY 감싸개.
//!
//! ConPTY(conhost)는 프로세스와 따로 화면을 내보내서, 곧바로 끝나는 명령의 마지막 출력은 프로세스가
//! 끝난 뒤에 파이프로 온다(재어 보니 4~16ms 뒤). alacritty_terminal의 이벤트 루프는 프로세스가 끝난 것을
//! 알면 그때까지 온 것만 읽고 끝나 이 출력을 버린다. 그래서 출력이 잠잠해진 뒤에 종료를 알린다.
//!
//! 또 ConPTY를 닫으면 셸도 끝나지만, 띄운 지 0.1초쯤 안에 닫으면 셸이 아직 콘솔에 붙지 않아 끝나지 않고
//! 남는다(앱이 끝나도 남아 폴더와 포트를 쥔다). 셸이 끝나도 그때 막 띄우던 자식은 남는다. 그런 것은 직접
//! 끝낸다([`Shell`]).

use std::io::{self, Read};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::ExitStatus;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{OnResize, WindowSize};
use alacritty_terminal::tty::{self, ChildEvent, EventedPty, EventedReadWrite};
use polling::os::iocp::{CompletionPacket, PollerIocpExt};
use polling::{Event, PollMode, Poller};
use windows_sys::Win32::Foundation::{HANDLE, WAIT_TIMEOUT};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};

/// 프로세스가 끝난 뒤 이만큼 출력이 없으면 다 온 것으로 본다. 끝을 알리는 신호가 없어 시간으로 판단한다.
const QUIET: Duration = Duration::from_millis(250);
/// 끝난 명령이 남긴 프로세스가 계속 출력해도 이 시간이 지나면 종료를 알린다.
const LIMIT: Duration = Duration::from_secs(2);

/// 띄운 지 이만큼 지난 셸은 콘솔에 붙은 것으로 본다. 재어 보니 0.1초면 붙지만 바쁜 PC를 생각해 넉넉히 둔다.
/// 붙은 셸은 ConPTY를 닫을 때 Windows가 정리할 시간을 주고 끝내므로 손대지 않는다. 너무 길면 셸에서 띄운
/// 창 프로그램까지 끝내게 되므로 더 늘리지 않는다.
const YOUNG: Duration = Duration::from_secs(3);
/// ConPTY를 닫은 뒤 갓 띄운 셸이 스스로 끝나기를 기다리는 시간.
const GRACE: Duration = Duration::from_secs(1);
/// 앱을 끌 때 셸들이 끝나기를 기다리는 가장 긴 시간.
const EXIT_LIMIT: Duration = Duration::from_secs(5);

/// 띄우자마자 닫아 아직 끝나는 중인 셸들. 다 끝나면 보내는 쪽이 사라진다.
static CLOSING: Mutex<Vec<Receiver<()>>> = Mutex::new(Vec::new());

/// 띄운 셸 프로세스. 버릴 때 갓 띄운 것이면 스스로 끝날 틈을 준 뒤, 셸과 그것이 띄운 것 가운데 남은 것을 끝낸다.
struct Shell {
    /// alacritty_terminal이 닫지 않는 핸들이라 늘 쓸 수 있다.
    handle: isize,
    /// 셸과 그 뒤에 셸이 띄우는 모든 프로세스의 묶음. 묶지 못했으면 셸만 끝낸다.
    job: Option<OwnedHandle>,
    /// ConPTY를 닫기 앞에 이미 끝났는지. 그러면 일부러 남긴 것(톰캣의 `startup.bat`이 띄운 서버 등)이 있을 수
    /// 있어 손대지 않는다.
    finished: bool,
    started: Instant,
    _closed: Sender<()>,
}

impl Shell {
    fn new(handle: isize, started: Instant, closed: Sender<()>) -> Self {
        // SAFETY: 이름과 보안 속성이 없는 묶음을 만들고, 받은 핸들은 `OwnedHandle`이 닫는다. 프로세스
        // 핸들은 `CreateProcessW`가 준 것이라 묶을 권한이 있다.
        let job = unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            (!job.is_null())
                .then(|| OwnedHandle::from_raw_handle(job))
                .filter(|job| AssignProcessToJobObject(job.as_raw_handle(), handle as HANDLE) != 0)
        };
        Self {
            handle,
            job,
            finished: false,
            started,
            _closed: closed,
        }
    }

    fn runs_after(&self, limit: Duration) -> bool {
        // SAFETY: 핸들은 프로세스가 끝나도 닫히지 않는다(`handle` 참고).
        let waited =
            unsafe { WaitForSingleObject(self.handle as HANDLE, limit.as_millis() as u32) };
        waited == WAIT_TIMEOUT
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        if self.finished || self.started.elapsed() > YOUNG {
            return;
        }
        self.runs_after(GRACE);
        // SAFETY: 두 핸들 모두 살아 있다. 이미 끝난 프로세스면 아무 일도 하지 않는다.
        unsafe {
            match &self.job {
                Some(job) => TerminateJobObject(job.as_raw_handle(), 1),
                None => TerminateProcess(self.handle as HANDLE, 1),
            }
        };
        // 끝내라는 요청은 바로 돌아온다. 폴더를 놓을 때까지 본다.
        self.runs_after(GRACE);
    }
}

/// 터미널 하나의 셸이 끝나는 것을 알 곳.
pub(crate) struct Closing {
    started: Instant,
    closed: Option<Receiver<()>>,
}

impl Drop for Closing {
    fn drop(&mut self) {
        if let Some(closed) = self.closed.take()
            && self.started.elapsed() <= YOUNG
        {
            let mut all = CLOSING.lock().unwrap_or_else(PoisonError::into_inner);
            all.retain(|c| c.try_recv() == Err(std::sync::mpsc::TryRecvError::Empty));
            all.push(closed);
        }
    }
}

/// 띄우자마자 닫은 셸들이 끝날 때까지 기다린다.
pub(crate) fn wait_closing() {
    let until = Instant::now() + EXIT_LIMIT;
    let all = std::mem::take(&mut *CLOSING.lock().unwrap_or_else(PoisonError::into_inner));
    for closed in all {
        let _ = closed.recv_timeout(until.saturating_duration_since(Instant::now()));
    }
}

pub(crate) struct Pty {
    /// 먼저 버려져 ConPTY를 닫는다. 그 뒤에 `shell`이 셸을 본다.
    inner: tty::Pty,
    poller: Option<Arc<Poller>>,
    /// 프로세스가 끝났으면 그 종료 상태와 알게 된 때.
    exit: Option<(Option<ExitStatus>, Instant)>,
    last_output: Instant,
    shell: Shell,
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.shell.finished = !self.shell.runs_after(Duration::ZERO);
    }
}

impl Pty {
    pub(crate) fn new(inner: tty::Pty) -> (Self, Closing) {
        let started = Instant::now();
        let (closing, closed) = channel();
        let handle = inner.child_watcher().raw_handle() as isize;
        let shell = Shell::new(handle, started, closing);
        let pty = Self {
            inner,
            poller: None,
            exit: None,
            last_output: started,
            shell,
        };
        let closing = Closing {
            started,
            closed: Some(closed),
        };
        (pty, closing)
    }
}

impl Read for Pty {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.reader().read(buf)?;
        if read > 0 {
            self.last_output = Instant::now();
        }
        Ok(read)
    }
}

impl EventedReadWrite for Pty {
    type Reader = Self;
    type Writer = <tty::Pty as EventedReadWrite>::Writer;

    unsafe fn register(
        &mut self,
        poll: &Arc<Poller>,
        interest: Event,
        mode: PollMode,
    ) -> io::Result<()> {
        self.poller = Some(poll.clone());
        // SAFETY: 호출자가 지켜야 할 조건을 그대로 넘긴다(`inner`는 `self`와 수명이 같다).
        unsafe { self.inner.register(poll, interest, mode) }?;
        // 감시를 걸기 앞에 끝났으면 alacritty_terminal은 이벤트 루프를 깨우지 않아 종료를 영영 모른다.
        if !self.shell.runs_after(Duration::ZERO) {
            poll.post(CompletionPacket::new(Event::readable(
                tty::PTY_CHILD_EVENT_TOKEN,
            )))?;
        }
        Ok(())
    }

    fn reregister(
        &mut self,
        poll: &Arc<Poller>,
        interest: Event,
        mode: PollMode,
    ) -> io::Result<()> {
        self.inner.reregister(poll, interest, mode)
    }

    fn deregister(&mut self, poll: &Arc<Poller>) -> io::Result<()> {
        self.inner.deregister(poll)
    }

    fn reader(&mut self) -> &mut Self::Reader {
        self
    }

    fn writer(&mut self) -> &mut Self::Writer {
        self.inner.writer()
    }
}

impl EventedPty for Pty {
    /// 프로세스가 끝났어도 출력이 잠잠해질 때까지는 `None`을 돌려주고, 그때 다시 불리도록 이벤트 루프를
    /// 깨운다. 그동안 이벤트 루프는 늦게 온 출력을 평소처럼 읽는다.
    fn next_child_event(&mut self) -> Option<ChildEvent> {
        if self.exit.is_none() {
            let ChildEvent::Exited(status) = self.inner.next_child_event()?;
            self.exit = Some((status, Instant::now()));
        }
        let (status, exited_at) = self.exit?;
        let settled = self.last_output.max(exited_at) + QUIET;
        let wait = settled
            .min(exited_at + LIMIT)
            .saturating_duration_since(Instant::now());
        if wait.is_zero() {
            return Some(ChildEvent::Exited(status));
        }
        let poller = self.poller.clone()?;
        let wake = std::thread::Builder::new()
            .name("conpty-exit-wait".to_owned())
            .spawn(move || {
                std::thread::sleep(wait);
                let event = Event::readable(tty::PTY_CHILD_EVENT_TOKEN);
                let _ = poller.post(CompletionPacket::new(event));
            });
        // 깨울 스레드를 못 띄우면 기다리지 않는다(종료를 영영 알리지 못하는 것보다 낫다).
        wake.is_err().then_some(ChildEvent::Exited(status))
    }
}

impl OnResize for Pty {
    fn on_resize(&mut self, window_size: WindowSize) {
        self.inner.on_resize(window_size);
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    use super::*;

    /// ConPTY를 닫아도 끝나지 않은 프로세스 대신, 거기 붙지 않은 보통 프로세스로 본다.
    /// `line`을 돌려 `ping`을 띄우게 한 뒤 셸을 버리고 모두 끝났는지 본다.
    fn close_young(name: &str, line: &str) {
        let dir = std::env::temp_dir().join(format!("ferrite-term-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut child = Command::new("cmd.exe")
            .args(["/d", "/c", line])
            .current_dir(&dir)
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        let (closing, closed) = channel();
        let shell = Shell::new(child.as_raw_handle() as isize, started, closing);
        // cmd가 ping을 띄울 때까지.
        std::thread::sleep(Duration::from_millis(500));
        drop(Closing {
            started,
            closed: Some(closed),
        });
        let closer = std::thread::spawn(move || drop(shell));
        wait_closing();
        assert!(child.try_wait().unwrap().is_some(), "셸이 남음");
        closer.join().unwrap();
        // 자식(ping)도 이 폴더에서 돌아, 남아 있으면 지우지 못한다.
        let gone = (0..30).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            std::fs::remove_dir(&dir).is_ok()
        });
        assert!(gone, "셸이 띄운 자식이 남음");
    }

    // 시험이 실패해도 ping은 20초쯤 뒤에 스스로 끝난다.
    #[test]
    fn 스스로_끝나지_않는_갓_띄운_셸은_자식까지_끝내고_기다릴_수_있다() {
        close_young("shell", "ping -n 20 127.0.0.1");
    }

    #[test]
    fn 갓_띄운_셸이_먼저_끝나도_남은_자식을_끝낸다() {
        close_young("child", "start /b ping -n 20 127.0.0.1");
    }

    /// 바쁜 PC에서는 짧은 명령이 읽기 스레드가 감시를 걸기 앞에 끝난다.
    #[test]
    fn 감시를_걸기_앞에_끝난_명령의_종료도_알린다() {
        let options = tty::Options {
            shell: Some(tty::Shell::new(
                "cmd.exe".to_owned(),
                ["/d", "/c", "exit 4"].map(String::from).to_vec(),
            )),
            ..Default::default()
        };
        let size = WindowSize {
            num_lines: 24,
            num_cols: 80,
            cell_width: 1,
            cell_height: 1,
        };
        let (mut pty, _closing) = Pty::new(tty::new(&options, size, 0).unwrap());
        assert!(!pty.shell.runs_after(Duration::from_secs(10)));
        // 끝난 것을 알리는 스레드가 돌 때까지.
        std::thread::sleep(Duration::from_millis(300));

        let poller = Arc::new(Poller::new().unwrap());
        // SAFETY: 아래에서 `pty`를 버리기 앞에 뗀다.
        unsafe { pty.register(&poller, Event::readable(0), PollMode::Level) }.unwrap();
        let started = Instant::now();
        let mut exit = None;
        while exit.is_none() && started.elapsed() < Duration::from_secs(5) {
            let mut events = polling::Events::new();
            let timeout = Some(Duration::from_secs(1));
            poller.wait(&mut events, timeout).unwrap();
            if events.iter().any(|e| e.key == tty::PTY_CHILD_EVENT_TOKEN) {
                exit = pty.next_child_event();
            }
        }
        pty.deregister(&poller).unwrap();
        let Some(ChildEvent::Exited(status)) = exit else {
            panic!("종료를 알리지 않음");
        };
        assert_eq!(status.and_then(|s| s.code()), Some(4));
    }
}
