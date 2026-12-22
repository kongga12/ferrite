//! 실제 셸을 PTY(Windows는 ConPTY)에 띄워 출력·입력·한글·크기 변경·종료를 본다.

use std::time::{Duration, Instant};

use ferrite_term::{Options, Terminal};

fn shell(args: &[&str]) -> (String, Vec<String>) {
    let args = args.iter().map(|a| (*a).to_owned()).collect();
    if cfg!(windows) {
        ("cmd.exe".to_owned(), args)
    } else {
        ("sh".to_owned(), args)
    }
}

fn spawn(shell: (String, Vec<String>)) -> Terminal {
    Terminal::spawn(
        &Options {
            working_directory: std::env::temp_dir(),
            columns: 80,
            lines: 24,
            shell: Some(shell),
            ..Default::default()
        },
        || {},
    )
    .expect("셸을 띄우지 못함")
}

/// `done`이 참이 될 때까지(최대 20초) 기다린다.
fn wait(terminal: &mut Terminal, what: &str, done: impl Fn(&Terminal) -> bool) {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(20) {
        terminal.poll();
        if done(terminal) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "{what} 시간 초과. 종료: {:?}, 화면:\n{}",
        terminal.exited(),
        terminal.snapshot().text()
    );
}

#[test]
fn 실행_구성의_명령_줄을_플랫폼_셸로_돌리고_환경_변수를_넘긴다() {
    // 따옴표가 든 줄을 그대로 넘기는지(Windows cmd는 C 런타임 이스케이프를 모른다) 함께 본다.
    let line = if cfg!(windows) {
        r#"echo "따옴표 안" %FERRITE_RUN%& exit 4"#
    } else {
        r#"echo "따옴표 안" "$FERRITE_RUN"; exit 4"#
    };
    let mut terminal = Terminal::spawn(
        &Options {
            working_directory: std::env::temp_dir(),
            columns: 80,
            lines: 24,
            command: Some(line.to_owned()),
            env: [("FERRITE_RUN".to_owned(), "run-ok".to_owned())].into(),
            ..Default::default()
        },
        || {},
    )
    .expect("명령을 띄우지 못함");
    wait(&mut terminal, "명령 출력과 종료", |t| {
        let text = t.snapshot().text();
        t.exited() == Some(Some(4))
            && text
                .lines()
                .any(|l| l.contains("따옴표 안") && l.contains("run-ok"))
    });
}

#[test]
fn 명령의_출력과_종료_코드를_받는다() {
    let args: &[&str] = if cfg!(windows) {
        &["/c", "echo hello-ferrite& echo 한글출력& exit 3"]
    } else {
        &["-c", "echo hello-ferrite; echo 한글출력; exit 3"]
    };
    let mut terminal = spawn(shell(args));
    // 종료 알림은 다른 스레드에서 오므로 마지막 출력보다 먼저 올 수 있다. 둘 다 기다린다.
    wait(&mut terminal, "출력과 종료", |t| {
        t.exited().is_some() && t.snapshot().text().contains("한글출력")
    });
    let text = terminal.snapshot().text();
    assert!(text.contains("hello-ferrite"), "{text}");
    assert_eq!(terminal.exited(), Some(Some(3)));
}

/// ConPTY는 곧바로 끝나는 명령의 마지막 출력을 프로세스가 끝난 뒤에 내보낸다.
#[test]
fn 곧바로_끝나는_명령의_마지막_출력도_남는다() {
    let args: &[&str] = if cfg!(windows) {
        &["/c", "echo first-line& echo last-line"]
    } else {
        &["-c", "echo first-line; echo last-line"]
    };
    let mut terminal = spawn(shell(args));
    wait(&mut terminal, "두 줄과 종료", |t| {
        let text = t.snapshot().text();
        t.exited().is_some() && text.contains("first-line") && text.contains("last-line")
    });
}

#[test]
fn 입력한_명령을_실행하고_한글은_두_칸이다() {
    let mut terminal = spawn(shell(&[]));
    terminal.write(&b"echo abc-ferrite\r"[..]);
    // 셸이 입력을 되돌려 보여 준 줄과 출력 줄, 두 번 보인다.
    wait(&mut terminal, "출력", |t| {
        t.snapshot().text().matches("abc-ferrite").count() >= 2
    });

    terminal.write("echo 가나다\r".as_bytes().to_vec());
    wait(&mut terminal, "한글 출력", |t| {
        t.snapshot().text().matches("가나다").count() >= 2
    });
    let snapshot = terminal.snapshot();
    let (line, column) = (0..snapshot.lines)
        .rev()
        .find_map(|line| {
            let cells = snapshot.line(line);
            cells
                .iter()
                .position(|c| c.c == '가')
                .map(|column| (line, column))
        })
        .unwrap();
    let cells = snapshot.line(line);
    assert!(cells[column].wide);
    assert!(cells[column + 1].spacer, "넓은 글자의 뒤 칸");
    assert_eq!(cells[column + 2].c, '나');

    terminal.resize(40, 10);
    assert_eq!(terminal.size(), (40, 10));
    assert_eq!(terminal.snapshot().cells.len(), 400);

    terminal.write(&b"exit\r"[..]);
    wait(&mut terminal, "종료", |t| t.exited().is_some());
}

#[test]
fn 고른_글자를_꺼낸다() {
    let args: &[&str] = if cfg!(windows) {
        &["/c", "echo select-me"]
    } else {
        &["-c", "echo select-me"]
    };
    let mut terminal = spawn(shell(args));
    wait(&mut terminal, "종료", |t| t.exited().is_some());
    let snapshot = terminal.snapshot();
    let line = (0..snapshot.lines)
        .find(|&l| {
            snapshot
                .line(l)
                .iter()
                .map(|c| c.c)
                .collect::<String>()
                .starts_with("select-me")
        })
        .unwrap();
    terminal.select((line, 0), (line, 5));
    assert_eq!(terminal.selection_text().as_deref(), Some("select"));
    assert!(terminal.snapshot().line(line)[0].selected);
    terminal.clear_selection();
    assert_eq!(terminal.selection_text(), None);
}

#[test]
fn 폭에서_접힌_줄을_잇는다() {
    let long = format!("start-{}-가나다-end", "0123456789".repeat(12));
    let line = format!("echo {long}& echo next& echo last");
    let args: &[&str] = if cfg!(windows) {
        &["/c", &line]
    } else {
        &["-c", &line.replace("& ", "; ")]
    };
    let mut terminal = spawn(shell(args));
    wait(&mut terminal, "종료", |t| {
        t.exited().is_some() && t.snapshot().text().contains("last")
    });
    let snapshot = terminal.snapshot();
    let rows: Vec<_> = (0..snapshot.lines)
        .filter(|&l| snapshot.whole_line(l).0.trim_end() == long)
        .collect();
    assert_eq!(rows.len(), 2, "{}", snapshot.text());
    let (text, places) = snapshot.whole_line(rows[1]);
    let at = |word: &str| {
        let byte = text.find(word).unwrap();
        places.iter().find(|(b, _)| *b == byte).unwrap().1
    };
    assert_eq!(at("start"), (rows[0], 0));
    // `start-`와 숫자 120개, `-` 다음. 화면은 80칸이고 한글은 두 칸씩이다.
    assert_eq!(at("가"), (rows[1], 127 - 80));
    assert_eq!(at("-end"), (rows[1], 127 - 80 + 6));
    assert_eq!(snapshot.whole_line(rows[1] + 1).0.trim_end(), "next");
    assert_eq!(snapshot.whole_line(snapshot.lines).0, "");
}

/// 셸이 남으면 작업 폴더를 쥐고 있어 지우지 못한다. 띄운 지 0.1초 안에 닫으면 ConPTY를 닫아도 셸이 끝나지 않는다.
#[cfg(windows)]
#[test]
fn 띄우자마자_닫아도_셸이_남지_않는다() {
    let root = std::env::temp_dir().join(format!("ferrite-term-close-{}", std::process::id()));
    let shells = [None, Some("ping -n 20 127.0.0.1".to_owned())];
    let mut dirs = Vec::new();
    for (i, command) in shells.iter().enumerate() {
        for wait in [0, 20, 30, 40, 60, 300] {
            let dir = root.join(format!("{i}-{wait}"));
            std::fs::create_dir_all(&dir).unwrap();
            let options = Options {
                working_directory: dir.clone(),
                columns: 80,
                lines: 24,
                command: command.clone(),
                ..Default::default()
            };
            let terminal = Terminal::spawn(&options, || {}).unwrap();
            std::thread::sleep(Duration::from_millis(wait));
            drop(terminal);
            dirs.push(dir);
        }
    }
    ferrite_term::wait_closing();
    // 셸이 띄운 자식(ping)은 조금 늦게 폴더를 놓는다. 남은 셸은 기다려도 놓지 않는다.
    let started = Instant::now();
    let mut left = dirs;
    while !left.is_empty() && started.elapsed() < Duration::from_secs(5) {
        left.retain(|dir| std::fs::remove_dir(dir).is_err());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(left.is_empty(), "셸이 남음: {left:?}");
    let _ = std::fs::remove_dir_all(&root);
}

/// 톰캣의 `startup.bat`처럼 서버를 따로 띄우고 바로 끝나는 명령이 있다.
#[cfg(windows)]
#[test]
fn 스스로_끝난_명령이_따로_띄운_것은_그대로_둔다() {
    let dir = std::env::temp_dir().join(format!("ferrite-term-detached-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let start = "Start-Process ping '-n 8 127.0.0.1' -WindowStyle Hidden";
    let options = Options {
        working_directory: dir.clone(),
        columns: 80,
        lines: 24,
        command: Some(format!("powershell -NoProfile -Command \"{start}\"")),
        ..Default::default()
    };
    let mut terminal = Terminal::spawn(&options, || {}).unwrap();
    wait(&mut terminal, "명령이 끝나기", |t| {
        t.exited().is_some()
    });
    assert_eq!(terminal.exited(), Some(Some(0)));
    drop(terminal);
    ferrite_term::wait_closing();
    std::thread::sleep(Duration::from_millis(300));
    // 돌고 있는 ping이 작업 폴더를 쥐고 있다.
    assert!(std::fs::remove_dir(&dir).is_err(), "따로 띄운 것이 끝남");
    let started = Instant::now();
    while std::fs::remove_dir(&dir).is_err() && started.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(100));
    }
}
