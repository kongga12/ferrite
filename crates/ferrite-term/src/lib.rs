//! 통합 터미널. Alacritty의 터미널 엔진(alacritty_terminal)으로 셸을 PTY(Windows ConPTY, Unix pty)에
//! 띄운다. PTY 출력은 그 읽기 스레드(`EventLoop`)가 화면 상태(`Term`)에 바로 반영하고, UI는
//! [`Terminal::snapshot`]으로 화면을 꺼내 그린다. UI(egui)와 떨어져 있어 단독으로 시험한다.

#[cfg(windows)]
mod conpty;

use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, OnceLock};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Row, Scroll};
use alacritty_terminal::index::{Boundary, Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{self, SEMANTIC_ESCAPE_CHARS, Term, TermMode};
use alacritty_terminal::tty;
pub use alacritty_terminal::vte::ansi::CursorShape;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};

/// 위로 되돌려 볼 수 있는 줄 수.
const SCROLLBACK: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Size {
    columns: usize,
    lines: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.lines
    }

    fn screen_lines(&self) -> usize {
        self.lines
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

impl Size {
    fn window(self) -> WindowSize {
        WindowSize {
            num_lines: self.lines as u16,
            num_cols: self.columns as u16,
            cell_width: 1,
            cell_height: 1,
        }
    }
}

enum Notice {
    Title(String),
    Exited(Option<i32>),
}

#[derive(Clone)]
struct Listener {
    notices: Sender<Notice>,
    /// 셸의 질의에 답을 보낼 곳. 이벤트 루프를 만든 뒤에 채운다.
    pty: Arc<OnceLock<EventLoopSender>>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        match event {
            // 셸이 물은 것(커서 위치 등)에 대한 터미널의 답. ConPTY는 시작할 때 커서 위치를 묻는다.
            Event::PtyWrite(text) => {
                if let Some(pty) = self.pty.get() {
                    let _ = pty.send(Msg::Input(text.into_bytes().into()));
                }
            }
            Event::Title(title) => {
                let _ = self.notices.send(Notice::Title(title));
            }
            Event::ResetTitle => {
                let _ = self.notices.send(Notice::Title(String::new()));
            }
            Event::ChildExit(status) => {
                let _ = self.notices.send(Notice::Exited(status.code()));
            }
            Event::Exit => {
                let _ = self.notices.send(Notice::Exited(None));
            }
            // 클립보드 읽기·쓰기 요청(OSC 52)은 받지 않는다(셸 출력이 클립보드를 엿보지 못하게).
            _ => {}
        }
        (self.wake)();
    }
}

#[derive(Default)]
pub struct Options {
    pub working_directory: PathBuf,
    pub columns: u16,
    pub lines: u16,
    /// (프로그램, 인자). 없으면 기본 셸(Windows PowerShell, Unix 사용자 셸).
    pub shell: Option<(String, Vec<String>)>,
    /// 있으면 `shell` 대신 이 명령 줄을 플랫폼 셸로 실행한다(실행 구성).
    pub command: Option<String>,
    /// 더할 환경 변수.
    pub env: HashMap<String, String>,
}

/// 명령 줄을 실행할 플랫폼 셸.
/// - Windows: `cmd /d /s /c "줄"`. cmd는 C 런타임과 따옴표 규칙이 달라, 줄을 이스케이프하지 않고
///   그대로 넘긴다(`/s`가 바깥 따옴표만 벗긴다). `.cmd`·`.bat`(mvn, gradle)도 PATH에서 찾는다.
/// - 그 밖: 사용자 셸을 로그인 셸(`-l -c`)로 띄워, 프로필이 정한 PATH(Homebrew·SDKMAN 등)를 쓴다.
///
/// 돌려주는 bool은 Windows에서 인자를 C 런타임 규칙으로 이스케이프할지.
fn command_shell(line: &str) -> (tty::Shell, bool) {
    #[cfg(windows)]
    {
        let args = ["/d", "/s", "/c"].map(String::from);
        let mut args = args.to_vec();
        args.push(format!("\"{line}\""));
        (tty::Shell::new("cmd.exe".to_owned(), args), false)
    }
    #[cfg(not(windows))]
    {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_owned());
        let args = vec!["-l".to_owned(), "-c".to_owned(), line.to_owned()];
        (tty::Shell::new(shell, args), true)
    }
}

pub struct Terminal {
    term: Arc<FairMutex<Term<Listener>>>,
    pty: EventLoopSender,
    notices: Receiver<Notice>,
    size: Size,
    title: String,
    /// 셸이 끝났으면 Some(종료 코드, 모르면 None).
    exited: Option<Option<i32>>,
    /// 쥐어 두는 PTY slave. 읽기 스레드는 화면 잠금을 못 잡으면 읽은 바이트를 들고 다시 읽는데,
    /// Linux에서 셸이 끝나 slave가 모두 닫히면 그 읽기가 EIO로 실패하고 들고 있던 바이트(마지막
    /// 출력)를 버린다. slave가 열려 있으면 EIO 대신 WouldBlock이 와서 잠금을 잡을 때까지 기다린다.
    /// 셸이 끝난 것은 SIGCHLD로 안다.
    #[cfg(unix)]
    _slave: std::os::fd::OwnedFd,
    #[cfg(windows)]
    _closing: conpty::Closing,
}

/// 닫은 터미널의 셸이 끝날 때까지 잠깐 기다린다. 앱이 끝나기 앞에 부른다. 셸은 뒤에서 끝나는데, Windows에서
/// 띄우자마자 닫은 셸은 앱이 먼저 끝나면 남는다. 그런 셸이 없으면 바로 돌아온다.
pub fn wait_closing() {
    #[cfg(windows)]
    conpty::wait_closing();
}

impl Terminal {
    /// 셸을 띄운다. `wake`는 출력이 오거나 셸이 끝날 때 PTY 스레드에서 불린다(화면을 다시 그리게).
    pub fn spawn(options: &Options, wake: impl Fn() + Send + Sync + 'static) -> io::Result<Self> {
        let size = Size {
            columns: usize::from(options.columns.max(2)),
            lines: usize::from(options.lines.max(1)),
        };
        let mut env = HashMap::from([
            ("TERM".to_owned(), "xterm-256color".to_owned()),
            ("COLORTERM".to_owned(), "truecolor".to_owned()),
        ]);
        env.extend(options.env.clone());
        let (shell, escape_args) = match &options.command {
            Some(line) => {
                let (shell, escape) = command_shell(line);
                (Some(shell), escape)
            }
            None => (
                options
                    .shell
                    .clone()
                    .map(|(program, args)| tty::Shell::new(program, args)),
                true,
            ),
        };
        #[cfg(not(windows))]
        let _ = escape_args;
        let tty_options = tty::Options {
            shell,
            working_directory: Some(options.working_directory.clone()),
            drain_on_exit: true,
            env,
            #[cfg(windows)]
            escape_args,
        };
        #[cfg(unix)]
        let (pty, slave) = {
            use tty::ToWinsize;
            let pair = rustix_openpty::openpty(None, Some(&size.window().to_winsize()))?;
            let slave = pair.user.try_clone()?;
            (
                tty::from_fd(&tty_options, 0, pair.controller, pair.user)?,
                slave,
            )
        };
        #[cfg(windows)]
        let (pty, closing) = conpty::Pty::new(tty::new(&tty_options, size.window(), 0)?);
        let (notices_tx, notices) = channel();
        let pty_sender = Arc::new(OnceLock::new());
        let listener = Listener {
            notices: notices_tx,
            pty: pty_sender.clone(),
            wake: Arc::new(wake),
        };
        let config = config();
        let term = Arc::new(FairMutex::new(Term::new(config, &size, listener.clone())));
        let event_loop = EventLoop::new(term.clone(), listener, pty, true, false)?;
        let sender = event_loop.channel();
        let _ = pty_sender.set(sender.clone());
        // 스레드는 Shutdown을 받거나 셸이 끝나면 스스로 끝난다.
        drop(event_loop.spawn());
        Ok(Self {
            term,
            pty: sender,
            notices,
            size,
            title: String::new(),
            exited: None,
            #[cfg(unix)]
            _slave: slave,
            #[cfg(windows)]
            _closing: closing,
        })
    }

    /// 셸에 바이트를 보낸다. 위로 스크롤해 둔 화면은 맨 아래로 돌린다.
    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        self.term.lock().scroll_display(Scroll::Bottom);
        let _ = self.pty.send(Msg::Input(bytes.into()));
    }

    /// 붙여 넣는다. 줄바꿈은 Enter(`\r`)로 바꾼다. 셸이 bracketed paste를 켰으면 감싸고, 그 안의 ESC는
    /// 뺀다(붙여 넣는 글자가 감싸기를 끝내고 명령을 실행하지 못하게).
    pub fn paste(&self, text: &str) {
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        let bracketed = self.term.lock().mode().contains(TermMode::BRACKETED_PASTE);
        let bytes = if bracketed {
            format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', ""))
        } else {
            text
        };
        self.write(bytes.into_bytes());
    }

    /// 화면 크기(글자 칸)를 바꾼다. 같으면 아무것도 하지 않는다.
    pub fn resize(&mut self, columns: u16, lines: u16) {
        let size = Size {
            columns: usize::from(columns.max(2)),
            lines: usize::from(lines.max(1)),
        };
        if size == self.size {
            return;
        }
        self.size = size;
        let mut term = self.term.lock();
        // 셸이 끝났으면 ConPTY가 다시 그리지 않는다. 대체 화면(vim 등)은 지난 줄이 없다.
        if cfg!(windows) && self.exited.is_none() && !term.mode().contains(TermMode::ALT_SCREEN) {
            resize_keeping_top(&mut term, size);
        } else {
            term.resize(size);
        }
        drop(term);
        let _ = self.pty.send(Msg::Resize(size.window()));
    }

    pub fn size(&self) -> (usize, usize) {
        (self.size.columns, self.size.lines)
    }

    /// PTY 스레드가 보낸 알림(제목, 종료)을 거둔다. 매 프레임 부른다.
    pub fn poll(&mut self) {
        for notice in self.notices.try_iter() {
            match notice {
                Notice::Title(title) => self.title = title,
                // 종료 코드를 아는 알림이 먼저 와도 뒤의 "끝남"이 덮지 않게 한다.
                Notice::Exited(code) => {
                    if code.is_some() || self.exited.is_none() {
                        self.exited = Some(code);
                    }
                }
            }
        }
    }

    /// 셸이 정한 제목(OSC 0·2). 없으면 빈 글자.
    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn exited(&self) -> Option<Option<i32>> {
        self.exited
    }

    /// 줄 단위로 스크롤한다(양수는 위로).
    pub fn scroll(&self, lines: i32) {
        self.term.lock().scroll_display(Scroll::Delta(lines));
    }

    /// 방향키를 응용 프로그램 모드(`ESC O A`)로 보낼지.
    pub fn app_cursor(&self) -> bool {
        self.term.lock().mode().contains(TermMode::APP_CURSOR)
    }

    fn point(&self, term: &Term<Listener>, line: usize, column: usize) -> Point {
        let offset = term.grid().display_offset() as i32;
        Point::new(
            Line(line as i32 - offset),
            Column(column.min(self.size.columns - 1)),
        )
    }

    /// 화면 위치(줄, 열)에서 끌어 고른다.
    pub fn select(&self, from: (usize, usize), to: (usize, usize)) {
        let mut term = self.term.lock();
        let start = self.point(&term, from.0, from.1);
        let end = self.point(&term, to.0, to.1);
        term.selection = Some(selection(start, end));
    }

    /// 화면 위치(줄, 열)의 낱말을 고른다. 빈칸·괄호·따옴표면 고른 것을 푼다.
    pub fn select_word(&self, at: (usize, usize)) {
        let mut term = self.term.lock();
        let point = self
            .point(&term, at.0, at.1)
            .grid_clamp(&*term, Boundary::Grid);
        term.selection = word_at(&term, point).map(|(start, end)| selection(start, end));
    }

    /// 화면 위치(줄, 열)의 줄을 고른다. 폭이 모자라 접힌 줄은 함께 고른다.
    pub fn select_line(&self, at: (usize, usize)) {
        let mut term = self.term.lock();
        let point = self
            .point(&term, at.0, at.1)
            .grid_clamp(&*term, Boundary::Grid);
        // `SelectionType::Lines`는 복사한 글 끝에 줄바꿈을 붙여, 붙여넣으면 셸이 바로 실행한다.
        let line = selection(term.line_search_left(point), term.line_search_right(point));
        term.selection = Some(line);
    }

    pub fn clear_selection(&self) {
        self.term.lock().selection = None;
    }

    pub fn selection_text(&self) -> Option<String> {
        self.term
            .lock()
            .selection_to_string()
            .filter(|t| !t.is_empty())
    }

    /// vim·less처럼 화면 전체를 쓰는 프로그램이 도는지(대체 화면).
    pub fn alt_screen(&self) -> bool {
        self.term.lock().mode().contains(TermMode::ALT_SCREEN)
    }

    /// 지난 줄까지 모두 찾아 `step`이 가리키는 곳을 고르고, 화면 밖이면 보이게 스크롤한다. `matches`는 줄 하나에서
    /// 찾은 바이트 범위들을 준다. 화면 위쪽 `covered`줄은 찾기 줄에 가려 보이지 않는 것으로 친다. (몇 번째, 모두 몇
    /// 개)를 돌려주고, 없으면 고른 것을 푼다.
    pub fn find(
        &self,
        matches: impl Fn(&str) -> Vec<Range<usize>>,
        step: Step,
        covered: usize,
    ) -> Option<(usize, usize)> {
        find(&mut self.term.lock(), matches, step, covered)
    }

    /// 지금 보이는 화면. 색은 RGB로 풀고, 반전은 앞뒤 색을 바꿔 둔다.
    pub fn snapshot(&self) -> Snapshot {
        let term = self.term.lock();
        let content = term.renderable_content();
        let (columns, lines) = (self.size.columns, self.size.lines);
        let offset = content.display_offset as i32;
        let mut cells = vec![Cell::default(); columns * lines];
        let mut wrapped = vec![false; lines];
        for indexed in content.display_iter {
            let line = indexed.point.line.0 + offset;
            let column = indexed.point.column.0;
            if line < 0 || line as usize >= lines || column >= columns {
                continue;
            }
            let cell = indexed.cell;
            let flags = cell.flags;
            wrapped[line as usize] |= flags.contains(Flags::WRAPLINE);
            let mut fg = resolve(term.colors(), cell.fg);
            let mut bg = resolve(term.colors(), cell.bg);
            if flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
                fg = fg.inverted(Paint::Background);
                bg = bg.inverted(Paint::Foreground);
            }
            cells[line as usize * columns + column] = Cell {
                c: shown(cell),
                fg,
                bg,
                bold: flags.contains(Flags::BOLD),
                italic: flags.contains(Flags::ITALIC),
                underline: flags.intersects(Flags::ALL_UNDERLINES),
                wide: flags.contains(Flags::WIDE_CHAR),
                spacer: flags.intersects(SPACER),
                selected: content.selection.is_some_and(|s| s.contains(indexed.point)),
                found: false,
            };
        }
        let cursor_line = content.cursor.point.line.0 + offset;
        let cursor = (content.cursor.shape != CursorShape::Hidden
            && (0..lines as i32).contains(&cursor_line))
        .then_some((cursor_line as usize, content.cursor.point.column.0));
        Snapshot {
            columns,
            lines,
            cells,
            wrapped,
            cursor,
            cursor_shape: content.cursor.shape,
            scrolled: content.display_offset > 0,
        }
    }
}

/// 찾은 것 가운데 어느 것을 고를지. 고른 것이 없으면 보이는 화면에서 센다. 끝에 닿으면 반대쪽 끝으로 간다.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// 지금 고른 자리나 그 위의 가장 가까운 것(검색어를 고칠 때).
    Near,
    Up,
    Down,
}

fn config() -> term::Config {
    term::Config {
        scrolling_history: SCROLLBACK,
        // `C:\work\A.java:42`와 `http://…`가 한 낱말이 되게 `:`에서는 끊지 않는다.
        semantic_escape_chars: SEMANTIC_ESCAPE_CHARS.replace(':', ""),
        ..Default::default()
    }
}

/// `start`부터 `end`까지(둘 다 든다) 고른 것.
fn selection(start: Point, end: Point) -> Selection {
    let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
    selection.update(end, Side::Right);
    selection
}

/// `point`에 있는 낱말의 처음과 끝. 낱말을 끊는 글자 위면 None.
fn word_at<T: EventListener>(term: &Term<T>, point: Point) -> Option<(Point, Point)> {
    let cell = &term.grid()[point];
    // 넓은 글자의 오른쪽 반은 빈칸으로 적혀 있다.
    if !cell.flags.intersects(SPACER) && term.semantic_escape_chars().contains(cell.c) {
        return None;
    }
    let start = term.semantic_search_left(point);
    let mut end = term.semantic_search_right(point);
    // `A.java:42: error:`에서 뒤에 붙은 `:`는 뺀다.
    if end > start && term.grid()[end].c == ':' {
        end = end.sub(term, Boundary::Grid, 1);
    }
    Some((start, end))
}

fn find<T: EventListener>(
    term: &mut Term<T>,
    matches: impl Fn(&str) -> Vec<Range<usize>>,
    step: Step,
    covered: usize,
) -> Option<(usize, usize)> {
    let mut found = Vec::new();
    // 폭이 모자라 접힌 줄은 이어 붙여 찾는다.
    let (mut text, mut places) = (String::new(), Vec::new());
    for line in term.topmost_line().0..=term.bottommost_line().0 {
        let row = &term.grid()[Line(line)];
        for (column, cell) in row.into_iter().enumerate() {
            if !cell.flags.intersects(SPACER) {
                places.push((text.len(), Point::new(Line(line), Column(column))));
                text.push(shown(cell));
            }
        }
        if wraps(row) {
            continue;
        }
        for range in matches(text.trim_end()) {
            let index = |byte| places.partition_point(|&(at, _)| at < byte);
            found.push((places[index(range.start)].1, places[index(range.end) - 1].1));
        }
        text.clear();
        places.clear();
    }
    if found.is_empty() {
        term.selection = None;
        return None;
    }
    let selected = term.selection.as_ref().and_then(|s| s.to_range(term));
    let top = Line(-(term.grid().display_offset() as i32));
    let before = |point| found.partition_point(|&(start, _)| start < point);
    let through = |point| found.partition_point(|&(start, _)| start <= point);
    let last = found.len() - 1;
    let i = match (step, selected.map(|s| s.start)) {
        (Step::Down, None) => before(Point::new(top, Column(0))),
        (Step::Down, Some(from)) => through(from),
        (_, None) => before(Point::new(top + term.screen_lines(), Column(0))).wrapping_sub(1),
        (Step::Up, Some(from)) => before(from).wrapping_sub(1),
        (Step::Near, Some(from)) => through(from).wrapping_sub(1),
    };
    let i = match step {
        Step::Down if i > last => 0,
        _ => i.min(last),
    };
    let (start, end) = found[i];
    term.selection = Some(selection(start, end));
    let screen = term.screen_lines();
    if !(top + covered..top + screen).contains(&start.line) {
        // 앞뒤 줄도 보이게 가운데에 둔다.
        let middle = (screen / 2).max(covered).min(screen - 1);
        let offset = middle as i32 - start.line.0;
        term.scroll_display(Scroll::Delta(offset + top.0));
    }
    Some((i + 1, found.len()))
}

/// 폭이 모자라 다음 줄로 이어지는 줄인지.
fn wraps(row: &Row<term::cell::Cell>) -> bool {
    row.last()
        .is_some_and(|cell| cell.flags.contains(Flags::WRAPLINE))
}

/// 넓은 글자가 차지하고 남긴 빈칸.
const SPACER: Flags = Flags::WIDE_CHAR_SPACER.union(Flags::LEADING_WIDE_CHAR_SPACER);

/// 보이는 글자. 프로그램이 숨긴 글은 빈칸이다.
fn shown(cell: &term::cell::Cell) -> char {
    if cell.flags.contains(Flags::HIDDEN) {
        ' '
    } else {
        cell.c
    }
}

/// 화면 맨 윗줄을 그대로 두고 크기를 바꾼다. 커서가 아래로 벗어날 때만 위로 민다.
///
/// ConPTY는 지난 줄을 모른 채 이렇게 크기를 바꾸고 화면 전체를 다시 그린다. `Term::resize`는 커지면 지난 줄을
/// 화면으로 당겨 오고(ConPTY가 그 위에 덮어 그려 사라진다), 좁아지면 아래가 비어 있어도 줄을 위로 민다(ConPTY가
/// 또 그려 겹친다).
fn resize_keeping_top<T: EventListener>(term: &mut Term<T>, size: Size) {
    let reflow = term.columns() != size.columns;
    let cursor = term.grid().cursor.point.line;
    // 윗줄에서 커서까지의 줄 수. 폭이 바뀌면 접힌 화면 줄이 아니라 이어진 줄로 센다.
    let above = if reflow {
        // ConPTY는 화면 위로 이어지는 줄을 모른다. 화면에 남은 부분을 새 줄로 다시 접는다.
        if term.history_size() > 0 {
            let last = term.last_column();
            term.grid_mut()[Line(-1)][last]
                .flags
                .remove(Flags::WRAPLINE);
        }
        (0..cursor.0)
            .filter(|&line| !wraps(&term.grid()[Line(line)]))
            .count()
    } else {
        cursor.0 as usize
    };
    // 커서 아래의 빈 줄을 먼저 치우면 접혀 늘어난 줄이 커서 위로만 쌓인다.
    term.resize(Size {
        lines: cursor.0 as usize + 1,
        ..size
    });
    term.resize(size);
    // 커서에서 위로 세어 앞의 윗줄을 찾는다. 당겨 온 지난 줄이 그 위에 있으면 다시 위로 민다.
    let grid = term.grid_mut();
    let mut left = above;
    let mut top = grid.cursor.point.line;
    while top > 0 {
        if !reflow || !wraps(&grid[top - 1]) {
            if left == 0 {
                break;
            }
            left -= 1;
        }
        top -= 1;
    }
    let screen = Line(0)..Line(size.lines as i32);
    grid.scroll_up(&screen, top.0 as usize);
    grid.cursor.point.line -= top;
    let selection = term.selection.take();
    term.selection = selection.and_then(|s| s.rotate(term, &screen, top.0));
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // 이벤트 루프를 끝내면 PTY가 닫혀 셸도 끝난다.
        let _ = self.pty.send(Msg::Shutdown);
    }
}

/// 칸의 색. 기본 앞·뒤 색은 UI 테마를 따르도록 따로 둔다.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Paint {
    #[default]
    Foreground,
    Background,
    Rgb(u8, u8, u8),
}

impl Paint {
    /// 반전한 칸에서 기본 색은 반대쪽 기본 색이 된다.
    fn inverted(self, default: Paint) -> Paint {
        match self {
            Paint::Foreground | Paint::Background => default,
            rgb => rgb,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub c: char,
    pub fg: Paint,
    pub bg: Paint,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    /// 두 칸을 차지하는 글자(한글 등)의 앞 칸.
    pub wide: bool,
    /// 넓은 글자의 뒤 칸(그리지 않는다).
    pub spacer: bool,
    pub selected: bool,
    /// 찾은 글자([`Snapshot::mark`]).
    pub found: bool,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            c: ' ',
            fg: Paint::Foreground,
            bg: Paint::Background,
            bold: false,
            italic: false,
            underline: false,
            wide: false,
            spacer: false,
            selected: false,
            found: false,
        }
    }
}

/// 화면의 (줄, 열).
pub type Spot = (usize, usize);

pub struct Snapshot {
    pub columns: usize,
    pub lines: usize,
    /// 줄 우선(`line * columns + column`).
    pub cells: Vec<Cell>,
    /// 폭이 모자라 다음 화면 줄로 이어지는 줄인지.
    pub wrapped: Vec<bool>,
    /// 보이는 커서(화면 줄, 열).
    pub cursor: Option<(usize, usize)>,
    pub cursor_shape: CursorShape,
    /// 위로 스크롤해 둔 상태.
    pub scrolled: bool,
}

impl Snapshot {
    pub fn line(&self, line: usize) -> &[Cell] {
        &self.cells[line * self.columns..(line + 1) * self.columns]
    }

    /// `line`이 든 줄 전체. 폭이 모자라 접힌 화면 줄은 이어 붙인다(화면 밖으로 밀려난 부분은 없다). 글자마다
    /// 바이트 위치와 화면의 (줄, 열)을 함께 준다.
    pub fn whole_line(&self, line: usize) -> (String, Vec<(usize, Spot)>) {
        let (mut text, mut places) = (String::new(), Vec::new());
        if line >= self.lines {
            return (text, places);
        }
        let first = (0..line)
            .rev()
            .take_while(|&above| self.wrapped[above])
            .last()
            .unwrap_or(line);
        for line in first..self.lines {
            for (column, cell) in self.line(line).iter().enumerate() {
                if !cell.spacer {
                    places.push((text.len(), (line, column)));
                    text.push(cell.c);
                }
            }
            if !self.wrapped[line] {
                break;
            }
        }
        (text, places)
    }

    /// 화면에서 찾은 글자들에 표시한다. `matches`는 [`Terminal::find`]의 것과 같다.
    pub fn mark(&mut self, matches: impl Fn(&str) -> Vec<Range<usize>>) {
        let mut line = 0;
        while line < self.lines {
            let (text, places) = self.whole_line(line);
            for range in matches(text.trim_end()) {
                for &(byte, (line, column)) in &places {
                    self.cells[line * self.columns + column].found |= range.contains(&byte);
                }
            }
            line = places.last().map_or(line, |&(_, (last, _))| last) + 1;
        }
    }

    /// 화면 글자(줄 끝 공백은 뺀다). 시험과 화면 읽기 프로그램용.
    pub fn text(&self) -> String {
        (0..self.lines)
            .map(|line| {
                let text: String = self
                    .line(line)
                    .iter()
                    .filter(|c| !c.spacer)
                    .map(|c| c.c)
                    .collect();
                text.trim_end().to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim_end()
            .to_owned()
    }
}

/// 셸이 바꾼 색(OSC 4·10·11)이 있으면 그것을, 없으면 기본 팔레트를 쓴다.
fn resolve(colors: &term::color::Colors, color: Color) -> Paint {
    let rgb = |c: Rgb| Paint::Rgb(c.r, c.g, c.b);
    match color {
        Color::Spec(c) => rgb(c),
        Color::Indexed(i) => colors[usize::from(i)].map_or_else(|| palette(i), rgb),
        Color::Named(named) => {
            let index = match named {
                NamedColor::Foreground
                | NamedColor::BrightForeground
                | NamedColor::DimForeground => {
                    return colors[NamedColor::Foreground as usize].map_or(Paint::Foreground, rgb);
                }
                NamedColor::Background => {
                    return colors[NamedColor::Background as usize].map_or(Paint::Background, rgb);
                }
                NamedColor::Cursor => return Paint::Foreground,
                NamedColor::DimBlack => 0,
                NamedColor::DimRed => 1,
                NamedColor::DimGreen => 2,
                NamedColor::DimYellow => 3,
                NamedColor::DimBlue => 4,
                NamedColor::DimMagenta => 5,
                NamedColor::DimCyan => 6,
                NamedColor::DimWhite => 7,
                other => other as u8,
            };
            colors[usize::from(index)].map_or_else(|| palette(index), rgb)
        }
    }
}

/// xterm 256색. 0~15는 어두운 배경에서 읽기 쉬운 값(VS Code 기본과 비슷하게). 밝은 배경에서 묻히는 색은 그리는 쪽이
/// 바탕을 보고 고친다.
fn palette(index: u8) -> Paint {
    const ANSI: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (205, 49, 49),
        (13, 188, 121),
        (229, 229, 16),
        (36, 114, 200),
        (188, 63, 188),
        (17, 168, 205),
        (229, 229, 229),
        (102, 102, 102),
        (241, 76, 76),
        (35, 209, 139),
        (245, 245, 67),
        (59, 142, 234),
        (214, 112, 214),
        (41, 184, 219),
        (255, 255, 255),
    ];
    let (r, g, b) = match index {
        0..16 => ANSI[usize::from(index)],
        16..232 => {
            let i = index - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            (level(i / 36), level(i / 6 % 6), level(i % 6))
        }
        _ => {
            let gray = 8 + (index - 232) * 10;
            (gray, gray, gray)
        }
    };
    Paint::Rgb(r, g, b)
}

/// 터미널에 보낼 수 있는 키(UI의 키에서 바꿔 넣는다).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Enter,
    Backspace,
    Tab,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    F(u8),
    Char(char),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

/// 키를 셸에 보낼 바이트(xterm 방식)로 바꾼다. 수식 키 없이 친 글자는 None이다(글자 입력으로 보낸다).
pub fn key_bytes(key: Key, mods: Mods, app_cursor: bool) -> Option<Vec<u8>> {
    let modifier = 1 + u8::from(mods.shift) + 2 * u8::from(mods.alt) + 4 * u8::from(mods.ctrl);
    let cursor = |end: char| {
        if modifier > 1 {
            format!("\x1b[1;{modifier}{end}")
        } else if app_cursor {
            format!("\x1bO{end}")
        } else {
            format!("\x1b[{end}")
        }
    };
    let tilde = |n: u8| {
        if modifier > 1 {
            format!("\x1b[{n};{modifier}~")
        } else {
            format!("\x1b[{n}~")
        }
    };
    let text = match key {
        Key::Enter if mods.alt => "\x1b\r".to_owned(),
        Key::Enter => "\r".to_owned(),
        Key::Backspace if mods.ctrl => "\x08".to_owned(),
        Key::Backspace if mods.alt => "\x1b\x7f".to_owned(),
        Key::Backspace => "\x7f".to_owned(),
        Key::Tab if mods.shift => "\x1b[Z".to_owned(),
        Key::Tab => "\t".to_owned(),
        Key::Escape => "\x1b".to_owned(),
        Key::Up => cursor('A'),
        Key::Down => cursor('B'),
        Key::Right => cursor('C'),
        Key::Left => cursor('D'),
        Key::Home => cursor('H'),
        Key::End => cursor('F'),
        Key::Insert => tilde(2),
        Key::Delete => tilde(3),
        Key::PageUp => tilde(5),
        Key::PageDown => tilde(6),
        Key::F(n @ 1..=4) => {
            let end = char::from(b'P' + n - 1);
            if modifier > 1 {
                format!("\x1b[1;{modifier}{end}")
            } else {
                format!("\x1bO{end}")
            }
        }
        Key::F(n @ 5..=12) => tilde([15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)]),
        Key::F(_) => return None,
        Key::Char(c) if mods.ctrl => {
            let code = match c.to_ascii_lowercase() {
                c @ 'a'..='z' => c as u8 - b'a' + 1,
                '@' | ' ' | '2' => 0,
                '[' | '3' => 0x1b,
                '\\' | '4' => 0x1c,
                ']' | '5' => 0x1d,
                '^' | '6' => 0x1e,
                '_' | '-' | '7' => 0x1f,
                '?' | '8' => 0x7f,
                _ => return None,
            };
            let prefix = if mods.alt { "\x1b" } else { "" };
            format!("{prefix}{}", char::from(code))
        }
        Key::Char(c) if mods.alt => format!("\x1b{c}"),
        Key::Char(_) => return None,
    };
    Some(text.into_bytes())
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::vte::ansi::Processor;

    use super::*;

    /// ConPTY가 다시 그리기 앞에도 화면과 커서가 맞아야 그사이에 온 출력이 제자리에 찍힌다.
    #[test]
    fn 크기를_바꿔도_윗줄과_커서가_같은_글자에_있다() {
        let size = |columns, lines| Size { columns, lines };
        for (count, to, top) in [
            (9, size(10, 12), "row6-abcde"),
            (9, size(20, 5), "row6-abcdefgh"),
            (9, size(20, 9), "row6-abcdefgh"),
            (2, size(7, 5), "row1-ab"),
            (2, size(4, 9), "row1"),
        ] {
            let from = size(10, 9);
            let mut term = Term::new(term::Config::default(), &from, VoidListener);
            let text: Vec<_> = (1..=count).map(|i| format!("row{i}-abcdefgh")).collect();
            Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new()
                .advance(&mut term, (text.join("\r\n") + "\r\n>").as_bytes());
            resize_keeping_top(&mut term, to);
            let row = |line: Line| {
                let cells = &term.grid()[line];
                let text: String = cells.into_iter().map(|cell| cell.c).collect();
                text.trim_end().to_owned()
            };
            assert_eq!(row(Line(0)), top, "{to:?}");
            assert_eq!(row(term.grid().cursor.point.line), ">", "{to:?}");
        }
    }

    fn filled(size: Size, text: &str) -> Term<VoidListener> {
        let mut term = Term::new(config(), &size, VoidListener);
        Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new()
            .advance(&mut term, text.replace('\n', "\r\n").as_bytes());
        term
    }

    fn word<'a>(word: &'a str) -> impl Fn(&str) -> Vec<Range<usize>> + 'a {
        move |text| {
            let found = text.match_indices(word);
            found.map(|(at, _)| at..at + word.len()).collect()
        }
    }

    #[test]
    fn 지난_줄까지_찾아_위아래로_옮기고_끝에서_돌아간다() {
        // 화면 셋째 줄까지가 지난 줄이다. "오류2"는 폭 8에서 접힌다.
        let size = Size {
            columns: 8,
            lines: 4,
        };
        let mut term = filled(size, "오류1\n..\nabcd오류2\n..\n..\n오류3\n..\n..");
        let mut go = |text: &str, step| {
            let at = find(&mut term, word(text), step, 0);
            let line = term.selection.as_ref().map(|s| {
                let start = s.to_range(&term).unwrap().start.line;
                start.0 + term.grid().display_offset() as i32
            });
            (at, term.selection_to_string(), line)
        };
        let hit = |i, text: &str, line| (Some((i, 3)), Some(text.to_owned()), Some(line));
        assert_eq!(go("오류", Step::Near), hit(3, "오류", 1));
        // 화면 밖이면 가운데로 오고, 맨 위에서는 더 올라가지 않는다.
        assert_eq!(go("오류", Step::Up), hit(2, "오류", 2));
        assert_eq!(go("오류", Step::Up), hit(1, "오류", 0));
        assert_eq!(go("오류", Step::Up), hit(3, "오류", 2));
        assert_eq!(go("오류", Step::Down), hit(1, "오류", 0));
        assert_eq!(go("오류", Step::Down), hit(2, "오류", 2));
        // 검색어를 고치면 그 자리에 머물고, 접힌 줄을 넘는 것도 찾는다.
        assert_eq!(go("오", Step::Near), hit(2, "오", 2));
        assert_eq!(
            go("오류2", Step::Near),
            (Some((1, 1)), Some("오류2".into()), Some(2))
        );
        assert_eq!(go("없음", Step::Near), (None, None, None));
        // 고른 것이 없으면 보이는 화면에서 센다.
        assert_eq!(go("오류", Step::Down).0, Some((1, 3)));
        go("없음", Step::Near);
        assert_eq!(go("오류", Step::Up).0, Some((2, 3)));
        go("없음", Step::Near);
        term.scroll_display(Scroll::Bottom);
        assert_eq!(find(&mut term, word("오류"), Step::Down, 0), Some((3, 3)));
    }

    #[test]
    fn 가려진_윗줄에_있는_것은_내려_보인다() {
        // 화면은 row5~row8이다.
        let rows: Vec<_> = (1..=8).map(|i| format!("row{i}")).collect();
        let size = |lines| Size { columns: 8, lines };
        for (lines, text, covered, line) in [
            (4, "row6", 1, 1),
            (4, "row6", 2, 2),
            (4, "row5", 1, 2),
            (4, "row5", 3, 3),
            // 모두 가려도 화면 안에 둔다.
            (4, "row7", 9, 3),
            // 더 올릴 지난 줄이 없으면 그대로다.
            (8, "row1", 2, 0),
        ] {
            let mut term = filled(size(lines), &rows.join("\n"));
            find(&mut term, word(text), Step::Near, covered);
            let start = term.selection.as_ref().unwrap().to_range(&term).unwrap();
            let at = start.start.line.0 + term.grid().display_offset() as i32;
            assert_eq!(at, line, "{lines} {text} {covered}");
        }
    }

    #[test]
    fn 화면에서_찾은_칸을_표시한다() {
        // "ab가|나c "처럼 네 칸에서 접힌 줄과 그 아래 줄.
        let cell = |c, wide| Cell {
            c,
            wide,
            ..Cell::default()
        };
        let spacer = Cell {
            spacer: true,
            ..Cell::default()
        };
        let (a, b, c) = (cell('a', false), cell('b', false), cell('c', false));
        let (ga, na, blank) = (cell('가', true), cell('나', true), Cell::default());
        let mut snapshot = Snapshot {
            columns: 4,
            lines: 3,
            cells: vec![a, b, ga, spacer, na, spacer, c, blank, a, blank, b, blank],
            wrapped: vec![true, false, false],
            cursor: None,
            cursor_shape: CursorShape::Block,
            scrolled: false,
        };
        let marked = |snapshot: &Snapshot| {
            let cells = snapshot.cells.iter().enumerate();
            let found = cells.filter(|(_, cell)| cell.found).map(|(i, _)| i);
            found.collect::<Vec<_>>()
        };
        snapshot.mark(word("가나"));
        assert_eq!(marked(&snapshot), [2, 4]);
        // 줄 끝의 빈칸은 찾지 않는다.
        snapshot.mark(|text| std::iter::once(text.len() - 1..text.len()).collect());
        assert_eq!(marked(&snapshot), [2, 4, 6, 10]);
    }

    #[test]
    fn 누른_자리의_낱말을_고른다() {
        let text = |term: &mut Term<VoidListener>, (start, end)| {
            term.selection = Some(selection(start, end));
            term.selection_to_string().unwrap()
        };
        let stack = "at a.B.run(B.java:42)";
        let error = "C:\\일감\\A.java:42: error";
        for (columns, line, at, expected) in [
            (40, stack, 13, Some("B.java:42")),
            (40, stack, 4, Some("a.B.run")),
            // 빈칸·괄호·글이 없는 자리에는 낱말이 없다.
            (40, stack, 2, None),
            (40, stack, 10, None),
            (40, stack, 30, None),
            (
                40,
                "http://localhost:8080/a.do \"b\"",
                5,
                Some("http://localhost:8080/a.do"),
            ),
            // 뒤에 붙은 `:`는 빼고, 넓은 글자는 오른쪽 반을 눌러도 같다.
            (40, error, 0, Some("C:\\일감\\A.java:42")),
            (40, error, 4, Some("C:\\일감\\A.java:42")),
            (40, "a 가 : b", 3, Some("가")),
            (40, "a 가 : b", 5, Some(":")),
            // 접힌 줄은 이어서 본다.
            (6, "ab cdefghij kl", 1, Some("ab")),
            (6, "ab cdefghij kl", 4, Some("cdefghij")),
        ] {
            let mut term = filled(Size { columns, lines: 4 }, line);
            let word = word_at(&term, Point::new(Line(0), Column(at)));
            let word = word.map(|word| text(&mut term, word));
            assert_eq!(word.as_deref(), expected, "{line} {at}");
        }
    }

    #[test]
    fn 고른_글자는_크기를_바꿔도_그대로다() {
        let size = |lines| Size { columns: 10, lines };
        let mut term = filled(size(4), "row1\nrow2\nrow3\nrow4\nrow5\nrow6");
        find(&mut term, word("row5"), Step::Near, 0);
        for lines in [6, 3] {
            resize_keeping_top(&mut term, size(lines));
            assert_eq!(
                term.selection_to_string().as_deref(),
                Some("row5"),
                "{lines}"
            );
        }
    }

    fn bytes(key: Key, mods: Mods) -> Vec<u8> {
        key_bytes(key, mods, false).unwrap()
    }

    #[test]
    fn 키는_xterm_방식으로_보낸다() {
        let none = Mods::default();
        let ctrl = Mods { ctrl: true, ..none };
        let shift = Mods {
            shift: true,
            ..none
        };
        assert_eq!(bytes(Key::Enter, none), b"\r");
        assert_eq!(bytes(Key::Backspace, none), b"\x7f");
        assert_eq!(bytes(Key::Up, none), b"\x1b[A");
        assert_eq!(
            key_bytes(Key::Up, none, true).unwrap(),
            b"\x1bOA",
            "응용 프로그램 모드"
        );
        assert_eq!(bytes(Key::Right, ctrl), b"\x1b[1;5C");
        assert_eq!(bytes(Key::Tab, shift), b"\x1b[Z");
        assert_eq!(bytes(Key::Delete, none), b"\x1b[3~");
        assert_eq!(bytes(Key::F(1), none), b"\x1bOP");
        assert_eq!(bytes(Key::F(12), none), b"\x1b[24~");
        assert_eq!(bytes(Key::Char('c'), ctrl), [3], "Ctrl+C는 인터럽트");
        assert_eq!(bytes(Key::Char('D'), ctrl), [4]);
        assert_eq!(bytes(Key::Char('['), ctrl), [0x1b]);
        assert_eq!(bytes(Key::Char('b'), Mods { alt: true, ..none }), b"\x1bb");
        assert_eq!(
            key_bytes(Key::Char('a'), none, false),
            None,
            "글자는 글자 입력으로"
        );
    }

    /// 조건이 맞을 때까지(최대 20초) 기다린다.
    #[cfg(target_os = "linux")]
    fn wait<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
        let start = std::time::Instant::now();
        loop {
            if let Some(value) = ready() {
                return value;
            }
            assert!(
                start.elapsed() < std::time::Duration::from_secs(20),
                "{what} 시간 초과"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// 화면을 그리는 중(잠금)에 명령이 마지막 출력을 내고 끝나도 그 출력이 화면에 남는다.
    /// alacritty_terminal의 읽기 스레드는 화면 잠금을 못 잡으면 읽은 바이트를 들고 다시 읽는데,
    /// Linux에서 셸이 끝나 PTY의 slave가 모두 닫히면 그 읽기가 EIO로 실패하고 들고 있던 바이트를 버린다.
    #[cfg(target_os = "linux")]
    #[test]
    fn 화면을_잠근_사이에_끝난_명령의_마지막_출력도_남는다() {
        let dir = std::env::temp_dir().join(format!("ferrite-term-eio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("pid");
        let script = format!("echo $$ > '{}'; read x; echo run-ok", pid_file.display());
        let options = Options {
            working_directory: dir.clone(),
            columns: 40,
            lines: 5,
            shell: Some(("sh".to_owned(), vec!["-c".to_owned(), script])),
            ..Default::default()
        };
        let terminal = Terminal::spawn(&options, || {}).unwrap();
        let pid: u32 = wait("셸 시작", || {
            std::fs::read_to_string(&pid_file).ok()?.trim().parse().ok()
        });
        {
            let _drawing = terminal.term.lock();
            // 잠근 뒤에 출력하게 한다(Enter로 read를 끝낸다).
            let _ = terminal.pty.send(Msg::Input(Cow::Borrowed(b"\r")));
            // 셸이 끝날 때까지(좀비가 되거나 거둬져 사라질 때까지) 잠근 채 기다린다.
            wait("셸 종료", || {
                match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                    Err(_) => Some(()),
                    Ok(stat) => stat
                        .rsplit(')')
                        .next()?
                        .trim_start()
                        .starts_with('Z')
                        .then_some(()),
                }
            });
        }
        wait("마지막 출력", || {
            terminal
                .snapshot()
                .text()
                .lines()
                .any(|l| l.trim() == "run-ok")
                .then_some(())
        });
        drop(terminal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 팔레트는_xterm_256색이다() {
        assert_eq!(palette(16), Paint::Rgb(0, 0, 0));
        assert_eq!(palette(21), Paint::Rgb(0, 0, 255));
        assert_eq!(palette(231), Paint::Rgb(255, 255, 255));
        assert_eq!(palette(232), Paint::Rgb(8, 8, 8));
        assert_eq!(palette(255), Paint::Rgb(238, 238, 238));
    }
}
