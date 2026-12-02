//! 언어 서버 설치 관리. 목록(`catalog`)에 고정한 버전을 `<root>/<이름>/<버전>/`에 둔다.
//! 내려받은 파일은 목록의 크기·SHA-256과 맞을 때만 풀고, 모두 끝나면 마지막에 설치 기록
//! (`RECORD`: 실행 파일의 상대 경로)을 쓴다. 기록이 없는 폴더는 중간에 멈춘 설치로 보고 무시한다.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig};

use crate::catalog::{self, Archive, Asset, Launch, Server, Source};
use crate::client::{ServerCommand, find_program, hide_console};
use crate::java;

pub const RECORD: &str = ".ferrite-bin";
/// 서버별 프로젝트 작업 폴더를 두는 곳(`<root>/.workspaces/<이름>/`).
const WORKSPACES: &str = ".workspaces";
/// 실패한 명령의 출력에서 보여 줄 마지막 줄 수.
const OUTPUT_TAIL_LINES: usize = 12;

#[derive(Debug)]
pub enum InstallError {
    /// 이 OS·CPU용 배포본이 없다.
    Unsupported,
    /// 다른 곳에서 받아 온 파일로 설치할 때 목록의 파일이 빠졌다(파일 이름들).
    MissingFiles(String),
    /// 설치에 필요한 도구를 찾지 못했다.
    MissingTool(&'static str),
    Network(String),
    Checksum {
        expected: String,
        actual: String,
    },
    /// 설치 명령(go, pip)이 실패했다. 출력의 마지막 부분을 담는다.
    Command(String),
    Io(io::Error),
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => write!(f, "이 OS·CPU용 배포본이 없습니다"),
            Self::MissingFiles(names) => {
                write!(f, "고른 파일 중 해시가 맞는 것이 없습니다: {names}")
            }
            Self::MissingTool(tool) => write!(f, "{tool} 명령을 찾을 수 없습니다(먼저 설치하세요)"),
            Self::Network(e) => write!(f, "내려받기 실패: {e}"),
            Self::Checksum { expected, actual } => write!(
                f,
                "파일이 목록과 다릅니다(손상 또는 변조). SHA-256 기대값 {expected}, 실제 {actual}"
            ),
            Self::Command(output) => write!(f, "설치 명령 실패: {output}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<io::Error> for InstallError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// 설치되어 있는 버전과 실행 파일.
#[derive(Debug, PartialEq, Eq)]
pub struct Installed {
    pub version: String,
    /// 버전 폴더.
    pub dir: PathBuf,
    pub bin: PathBuf,
}

impl Installed {
    pub fn is_outdated(&self, server: &Server) -> bool {
        self.version != server.version
    }
}

/// 이 플랫폼에 설치할 배포 파일들. 첫 파일이 실행 대상이다.
pub fn assets(server: &Server) -> Vec<&'static Asset> {
    let Source::Release(assets) = server.source else {
        return Vec::new();
    };
    let fits = |want: &str, have: &str| want.is_empty() || want == have;
    assets
        .iter()
        .filter(|a| fits(a.os, std::env::consts::OS) && fits(a.arch, std::env::consts::ARCH))
        .collect()
}

/// 이 플랫폼에서 Ferrite가 설치해 줄 수 있는가(go·python 같은 도구 유무는 설치할 때 확인한다).
pub fn installable(server: &Server) -> bool {
    match server.source {
        Source::Release(_) => !assets(server).is_empty(),
        Source::Go(_) | Source::Pip(_) | Source::Npm { .. } => true,
        Source::Builtin(_) => false,
    }
}

/// 내장 서버를 띄울 Ferrite 실행 파일. 테스트 실행 파일(`ferrite-<해시>`)처럼 서버 플래그를
/// 모르는 실행 파일이면 None(그때는 PATH의 단독 실행 파일을 찾는다).
fn builtin_exe() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .filter(|exe| exe.file_stem().is_some_and(|stem| stem == "ferrite"))
}

/// 설치본. 고정 버전을 먼저, 없으면 예전 버전(Ferrite를 올린 뒤 아직 업데이트하지 않은 것).
pub fn installed(root: &Path, server: &Server) -> Option<Installed> {
    let base = root.join(folder(server));
    let record = record(server);
    let read = |version: &str| {
        let dir = base.join(version);
        let bin = dir.join(fs::read_to_string(dir.join(&record)).ok()?.trim());
        bin.is_file().then(|| Installed {
            version: version.to_owned(),
            dir,
            bin,
        })
    };
    read(server.version).or_else(|| {
        fs::read_dir(&base)
            .ok()?
            .flatten()
            .find_map(|entry| read(&entry.file_name().to_string_lossy()))
    })
}

/// 서버 실행 명령. Ferrite가 설치한 것이 있으면 그것을, 없으면 PATH에서 찾는다.
/// 어디에도 없으면 None, 있지만 띄울 수 없으면(런타임이 없거나 낮음) 그 이유.
/// `project`는 프로젝트 루트로, 프로젝트별 작업 폴더가 필요한 서버(jdt.ls)가 쓴다.
pub fn command(
    root: &Path,
    server: &Server,
    project: &Path,
) -> Option<Result<ServerCommand, String>> {
    let mut args: Vec<String> = server.args.iter().map(|a| (*a).to_owned()).collect();
    if let Source::Builtin(flag) = server.source
        && let Some(program) = builtin_exe()
    {
        args.insert(0, flag.to_owned());
        return Some(Ok(ServerCommand {
            program,
            args,
            ..Default::default()
        }));
    }
    let Some(installed) = installed(root, server) else {
        let program = find_program(server.program)?;
        if server.launch == Launch::Jdtls {
            // 직접 설치한 jdtls 스크립트도 작업 폴더는 Ferrite가 정한다(Java·Lombok은 스크립트 몫).
            args.push("-data".into());
            args.push(
                workspace_dir(root, server, project)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        return Some(Ok(ServerCommand {
            program,
            args,
            ..Default::default()
        }));
    };
    Some(match server.launch {
        Launch::Binary => Ok(ServerCommand {
            program: installed.bin,
            args,
            ..Default::default()
        }),
        Launch::Runtime(runtime) => find_program(runtime)
            .map(|program| ServerCommand {
                program,
                args: std::iter::once(installed.bin.to_string_lossy().into_owned())
                    .chain(args)
                    .collect(),
                ..Default::default()
            })
            .ok_or_else(|| {
                format!(
                    "{}을(를) 실행하려면 {runtime}이(가) 필요합니다",
                    server.name
                )
            }),
        Launch::Jdtls => java::find_java().map(|(java, major)| {
            let data = workspace_dir(root, server, project);
            // Spring Boot LS가 설치되어 있으면 그 확장 번들을 실어야 중계가 된다. java-debug도 번들로 싣는다.
            let mut bundles = catalog::by_launch(Launch::SpringBoot)
                .and_then(|spring| crate::install::installed(root, spring))
                .map(|spring| java::spring_bundles(&spring.dir))
                .unwrap_or_default();
            bundles.extend(
                catalog::ADAPTERS
                    .iter()
                    .filter(|a| a.launch == Launch::JdtlsBundle)
                    .filter_map(|a| crate::install::installed(root, a))
                    .map(|i| i.bin),
            );
            java::jdtls_command(java, major, &installed.dir, &installed.bin, &data, &bundles)
        }),
        Launch::JdtlsBundle => Err(format!(
            "{}은(는) jdt.ls에 싣는 확장이라 따로 띄우지 않습니다",
            server.name
        )),
        Launch::SpringBoot => java::find_java().map(|(java, _)| {
            let log = workspace_dir(root, server, project).join("server.log");
            java::spring_boot_command(java, &installed.bin, &log, project)
        }),
    })
}

/// 프로젝트별 작업 폴더(jdt.ls의 색인 등). 설치 폴더와 따로 두어 업데이트해도 남는다.
fn workspace_dir(root: &Path, server: &Server, project: &Path) -> PathBuf {
    let hash: String = Sha256::digest(project.to_string_lossy().as_bytes())[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let name = project
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    root.join(WORKSPACES)
        .join(server.name)
        .join(format!("{name}-{hash}"))
}

/// 고정 버전을 설치한다. 오래 걸리므로 UI 스레드가 아닌 곳에서 부른다.
/// `progress(받은 바이트, 전체 바이트)`는 내려받는 동안만 불린다.
pub fn install(
    root: &Path,
    server: &Server,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<(), InstallError> {
    install_with(&agent(), root, server, progress)
}

fn install_with(
    agent: &Agent,
    root: &Path,
    server: &Server,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<(), InstallError> {
    match server.source {
        Source::Builtin(_) => Err(InstallError::Unsupported),
        Source::Release(_) => {
            let assets = assets(server);
            let main = assets.first().ok_or(InstallError::Unsupported)?;
            let dir = fresh_version_dir(root, server)?;
            // 버전 폴더 옆에 둔다(버전에 점이 있어 with_extension은 못 쓴다).
            let download = root
                .join(server.name)
                .join(format!("{}.download", server.version));
            let total: u64 = assets.iter().map(|a| a.size).sum();
            let mut done = 0;
            for asset in &assets {
                let result = fetch(
                    agent,
                    asset.url,
                    asset.size,
                    &download,
                    &mut |received, _| progress(done + received, total),
                )
                .and_then(|()| verify(&download, asset.size, asset.sha256))
                .and_then(|()| unpack(asset, &download, &dir));
                let _ = fs::remove_file(&download);
                result?;
                done += asset.size;
            }
            finish(root, server, &dir, main.bin)
        }
        Source::Go(module) => {
            let go = find_program("go").ok_or(InstallError::MissingTool("go"))?;
            let dir = fresh_version_dir(root, server)?;
            run(Command::new(go)
                .args(["install", &format!("{module}@{}", server.version)])
                .env("GOBIN", &dir))?;
            finish(
                root,
                server,
                &dir,
                &format!("{}{}", server.program, std::env::consts::EXE_SUFFIX),
            )
        }
        Source::Npm {
            package,
            bin,
            folder,
        } => {
            let npm = find_program("npm").ok_or(InstallError::MissingTool("npm"))?;
            // 같은 폴더에 npm 둘이 함께 설치하면 서로의 파일을 지워 실패한다(HTML·CSS·JSON을 연달아 누를 때).
            let _one_at_a_time = lock(&NPM);
            // 같이 쓰는 폴더는 다른 서버의 설치를 지우지 않는다. 같은 판이 이미 있으면 기록만 더한다.
            let dir = if folder.is_some() {
                let dir = version_dir(root, server);
                fs::create_dir_all(&dir)?;
                dir
            } else {
                fresh_version_dir(root, server)?
            };
            if folder.is_none() || npm_version(&dir, package).as_deref() != Some(server.version) {
                run(Command::new(npm)
                    .args(["install", "--prefix"])
                    .arg(&dir)
                    .args(["--no-audit", "--no-fund", "--omit=dev", "--ignore-scripts"])
                    .arg(format!("{package}@{}", server.version)))?;
            }
            finish(root, server, &dir, &npm_bin(bin))
        }
        Source::Pip(package) => {
            let python = python().ok_or(InstallError::MissingTool("python"))?;
            // 가상환경은 옮기면 깨지므로 처음부터 최종 위치에 만든다.
            let dir = fresh_version_dir(root, server)?;
            run(Command::new(python).args(["-m", "venv"]).arg(&dir))?;
            let scripts = if cfg!(windows) { "Scripts" } else { "bin" };
            let exe = std::env::consts::EXE_SUFFIX;
            run(Command::new(dir.join(scripts).join(format!("python{exe}")))
                .args([
                    "-m",
                    "pip",
                    "install",
                    "--disable-pip-version-check",
                    "--no-input",
                ])
                .arg(format!("{package}=={}", server.version)))?;
            finish(
                root,
                server,
                &dir,
                &format!("{scripts}/{}{exe}", server.program),
            )
        }
    }
}

/// 다른 곳에서 받아 온 배포 파일들로 설치한다(인터넷이 막힌 환경). 목록의 파일마다 크기와
/// 해시가 같은 파일이 하나씩 있어야 한다. 파일 이름은 보지 않는다.
pub fn install_from_files(
    root: &Path,
    server: &Server,
    files: &[PathBuf],
) -> Result<(), InstallError> {
    let assets = assets(server);
    let main = assets.first().ok_or(InstallError::Unsupported)?;
    let mut matched = Vec::new();
    let mut missing = Vec::new();
    for asset in &assets {
        match files
            .iter()
            .find(|f| verify(f, asset.size, asset.sha256).is_ok())
        {
            Some(file) => matched.push((*asset, file)),
            None => missing.push(asset.url.rsplit('/').next().unwrap_or(asset.url)),
        }
    }
    if !missing.is_empty() {
        return Err(InstallError::MissingFiles(missing.join(", ")));
    }
    let dir = fresh_version_dir(root, server)?;
    for (asset, file) in matched {
        unpack(asset, file, &dir)?;
    }
    finish(root, server, &dir, main.bin)
}

/// 설치본을 모두 지운다. 서버가 실행 중이면(Windows) 실패할 수 있다.
pub fn uninstall(root: &Path, server: &Server) -> io::Result<()> {
    // 작업 폴더는 캐시라 지우는 데 실패해도 상관없다.
    let _ = fs::remove_dir_all(root.join(WORKSPACES).join(server.name));
    let base = root.join(folder(server));
    if folder(server) != server.name {
        // 같이 쓰는 폴더: 이 서버의 기록만 지우고, 기록이 하나도 남지 않은 버전 폴더를 지운다. 다른 서버가
        // 그 폴더에 설치하는 중이면 끝나기를 기다린다.
        let _one_at_a_time = lock(&NPM);
        let entries = match fs::read_dir(&base) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        for dir in entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
            let _ = fs::remove_file(dir.join(record(server)));
            let left = fs::read_dir(&dir)?
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with(RECORD));
            if !left {
                fs::remove_dir_all(&dir)?;
            }
        }
        // 비었을 때만 지워진다.
        let _ = fs::remove_dir(&base);
        return Ok(());
    }
    match fs::remove_dir_all(base) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

pub(crate) fn agent() -> Agent {
    Agent::config_builder()
        .https_only(true)
        // 회사망의 TLS 검사 프록시처럼 OS에 추가된 루트 인증서도 믿도록 OS 검증기를 쓴다.
        // 프록시 자체는 HTTPS_PROXY 등 환경 변수에서 읽는다(ureq 기본).
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .user_agent(concat!("ferrite/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

/// 고정한 크기·SHA-256과 맞는 파일만 `dest`에 둔다(언어 서버 밖의 배포 파일, 예: 프로젝트
/// 템플릿). 받는 동안은 옆의 `.download` 파일에 쓰고, 맞지 않으면 지운다. UI 스레드가 아닌
/// 곳에서 부른다.
pub fn download(
    url: &str,
    size: u64,
    sha256: &str,
    dest: &Path,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<(), InstallError> {
    download_with(&agent(), url, size, sha256, dest, progress)
}

fn download_with(
    agent: &Agent,
    url: &str,
    size: u64,
    sha256: &str,
    dest: &Path,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<(), InstallError> {
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut partial = dest.as_os_str().to_owned();
    partial.push(".download");
    let partial = PathBuf::from(partial);
    let result = fetch(agent, url, size, &partial, progress)
        .and_then(|()| verify(&partial, size, sha256))
        .and_then(|()| Ok(fs::rename(&partial, dest)?));
    let _ = fs::remove_file(&partial);
    result
}

/// 잠깐의 서버 오류로 실패한 내려받기를 다시 하기 전에 기다리는 시간(차례로, 다 쓰면 실패).
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];

/// 내려받는다. 목록의 크기보다 많이 오면 거기서 멈춘다(검증에서 걸린다). 잠깐의 서버 오류면 처음부터 다시 받는다.
fn fetch(
    agent: &Agent,
    url: &str,
    size: u64,
    dest: &Path,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<(), InstallError> {
    fetch_retrying(agent, url, size, dest, &RETRY_DELAYS, progress)
}

fn fetch_retrying(
    agent: &Agent,
    url: &str,
    size: u64,
    dest: &Path,
    delays: &[Duration],
    progress: &mut dyn FnMut(u64, u64),
) -> Result<(), InstallError> {
    let mut delays = delays.iter();
    loop {
        let Err(error) = fetch_once(agent, url, size, dest, progress)? else {
            return Ok(());
        };
        match delays.next().filter(|_| is_transient(&error)) {
            Some(delay) => std::thread::sleep(*delay),
            None => return Err(InstallError::Network(error.to_string())),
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

/// 한 번 내려받는다. 안쪽은 네트워크 오류, 바깥은 파일을 쓰지 못한 오류다(디스크가 찬 것은 다시 받아도 같다).
fn fetch_once(
    agent: &Agent,
    url: &str,
    size: u64,
    dest: &Path,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Result<(), ureq::Error>, InstallError> {
    let mut response = match agent.get(url).call() {
        Ok(response) => response,
        Err(e) => return Ok(Err(e)),
    };
    let mut body = response.body_mut().as_reader().take(size + 1);
    let mut file = File::create(dest)?;
    let mut buf = vec![0; 64 * 1024];
    let mut received = 0;
    loop {
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return Ok(Err(e.into())),
        };
        file.write_all(&buf[..n])?;
        received += n as u64;
        progress(received, size);
    }
    file.sync_all()?;
    Ok(Ok(()))
}

/// 검증한 배포 파일을 버전 폴더에 푼다. 경로는 폴더 밖으로 나가지 못하게 정리된다
/// (zip·tar 크레이트의 extract·unpack).
fn unpack(asset: &Asset, file: &Path, dir: &Path) -> Result<(), InstallError> {
    let open = || File::open(file).map(BufReader::new);
    match asset.archive {
        Archive::Gz => {
            io::copy(
                &mut GzDecoder::new(open()?),
                &mut File::create(dir.join(asset.bin))?,
            )?;
        }
        Archive::Zip => zip::ZipArchive::new(File::open(file)?)
            .and_then(|mut zip| zip.extract(dir))
            .map_err(io::Error::other)?,
        Archive::TarGz => tar::Archive::new(GzDecoder::new(open()?)).unpack(dir)?,
        Archive::Plain => {
            fs::copy(file, dir.join(asset.bin))?;
        }
    }
    Ok(())
}

fn verify(file: &Path, expected_size: u64, sha256: &str) -> Result<(), InstallError> {
    let mut reader = File::open(file)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    let mut size = 0;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    let actual: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if size == expected_size && actual == sha256 {
        Ok(())
    } else {
        Err(InstallError::Checksum {
            expected: sha256.to_owned(),
            actual,
        })
    }
}

fn version_dir(root: &Path, server: &Server) -> PathBuf {
    root.join(folder(server)).join(server.version)
}

/// 설치 폴더 이름(`<root>/<이름>/<버전>/`). 같은 npm 꾸러미를 쓰는 서버들은 한 폴더를 같이 쓴다.
fn folder(server: &Server) -> &'static str {
    match server.source {
        Source::Npm {
            folder: Some(folder),
            ..
        } => folder,
        _ => server.name,
    }
}

/// 설치 기록 파일 이름. 폴더를 같이 쓰면 서버마다 따로 둔다.
fn record(server: &Server) -> String {
    if folder(server) == server.name {
        RECORD.to_owned()
    } else {
        format!("{RECORD}-{}", server.name)
    }
}

/// npm 설치와 같이 쓰는 폴더 지우기를 하나씩 한다.
static NPM: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock(mutex: &std::sync::Mutex<()>) -> std::sync::MutexGuard<'_, ()> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 설치 폴더의 npm 꾸러미 판(`node_modules/<꾸러미>/package.json`).
fn npm_version(dir: &Path, package: &str) -> Option<String> {
    let text =
        fs::read_to_string(dir.join("node_modules").join(package).join("package.json")).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(json.get("version")?.as_str()?.to_owned())
}

/// npm 꾸러미의 실행 대상 경로: `{platform}`·`{arch}`는 Node의 이름(`win32`·`darwin`, `x64`·`arm64`)으로,
/// `{exe}`는 실행 파일 꼬리로 바꾼다.
fn npm_bin(template: &str) -> String {
    let platform = match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        os => os,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        arch => arch,
    };
    template
        .replace("{platform}", platform)
        .replace("{arch}", arch)
        .replace("{exe}", std::env::consts::EXE_SUFFIX)
}

/// 같은 버전의 이전(실패한) 설치 흔적을 지우고 빈 폴더를 만든다.
fn fresh_version_dir(root: &Path, server: &Server) -> io::Result<PathBuf> {
    let dir = version_dir(root, server);
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// 실행 파일을 확인하고 설치 기록을 쓴 뒤 예전 버전을 치운다.
fn finish(root: &Path, server: &Server, dir: &Path, bin: &str) -> Result<(), InstallError> {
    let Some(bin) = resolve_bin(dir, bin) else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "설치했지만 실행 파일이 없습니다: {}",
                dir.join(bin).display()
            ),
        )
        .into());
    };
    // 압축에 실행 권한이 빠진 경우에만 준다. 가상환경의 python처럼 남의 파일을 가리키는 링크는 이미
    // 실행할 수 있고, 그 대상의 권한은 바꿀 수 없다(macOS에서 "Operation not permitted").
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(&bin);
        if fs::metadata(&path)?.permissions().mode() & 0o100 == 0 {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        }
    }
    fs::write(dir.join(record(server)), &bin)?;
    // 실행 중인 예전 버전은 Windows에서 지워지지 않는다. 다음 설치 때 다시 치운다.
    for entry in fs::read_dir(root.join(folder(server)))?.flatten() {
        if entry.file_name() != server.version && entry.path().is_dir() {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    Ok(())
}

/// 설치 폴더 기준 실행 파일 경로. 파일 이름의 `*` 하나는 실제 파일 이름으로 바꾼다.
fn resolve_bin(dir: &Path, bin: &str) -> Option<String> {
    let Some((head, suffix)) = bin.split_once('*') else {
        return dir.join(bin).is_file().then(|| bin.to_owned());
    };
    let (parent, prefix) = head.rsplit_once('/').unwrap_or(("", head));
    fs::read_dir(dir.join(parent))
        .ok()?
        .flatten()
        .find_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let fits = name.starts_with(prefix) && name.ends_with(suffix) && entry.path().is_file();
            fits.then(|| match parent {
                "" => name,
                _ => format!("{parent}/{name}"),
            })
        })
}

fn python() -> Option<PathBuf> {
    let candidates: &[&str] = if cfg!(windows) {
        &["py", "python", "python3"]
    } else {
        &["python3", "python"]
    };
    candidates.iter().find_map(|name| find_program(name))
}

fn run(command: &mut Command) -> Result<(), InstallError> {
    hide_console(command);
    let output = command.stdin(Stdio::null()).output()?;
    if output.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&output.stderr) + String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(OUTPUT_TAIL_LINES)..].join("\n");
    Err(InstallError::Command(format!(
        "{} ({})",
        tail, output.status
    )))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, Write};
    use std::net::TcpListener;
    use std::thread;

    use flate2::Compression;
    use flate2::write::GzEncoder;

    use super::*;
    use crate::catalog::{SERVERS, for_language};

    fn temp_root(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ferrite-install-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sha256(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// 모든 플랫폼 공통 배포 파일 하나. 목록 항목은 'static이어야 해서 누수시킨다.
    fn test_asset(url: String, bytes: &[u8], archive: Archive, bin: &'static str) -> Asset {
        Asset {
            os: "",
            arch: "",
            url: url.leak(),
            sha256: sha256(bytes).leak(),
            size: bytes.len() as u64,
            archive,
            bin,
        }
    }

    fn server_with(assets: Vec<Asset>) -> Server {
        Server {
            name: "test-ls",
            languages: &["test"],
            version: "2.0",
            program: "test-ls-not-on-path",
            args: &["--stdio"],
            launch: Launch::Binary,
            source: Source::Release(Vec::leak(assets)),
        }
    }

    fn test_server(url: String, bytes: &[u8], archive: Archive, bin: &'static str) -> Server {
        server_with(vec![test_asset(url, bytes, archive, bin)])
    }

    fn zip_bytes(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        for (name, data) in files {
            zip.start_file(
                *name,
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn 목록은_https_고정_해시와_언어를_갖춘다() {
        // 디버그 어댑터도 같은 설치 폴더를 쓰므로 함께 본다.
        for server in crate::catalog::all() {
            assert!(!server.languages.is_empty(), "{}", server.name);
            if let Source::Release(assets) = server.source {
                // 첫 파일(서버 본체)의 주소에는 고정 버전이 들어 있어야 한다.
                assert!(assets[0].url.contains(server.version), "{}", assets[0].url);
                for a in assets {
                    let hosts = [
                        "https://github.com/",
                        "https://download.eclipse.org/",
                        "https://repo1.maven.org/",
                        "https://open-vsx.org/",
                    ];
                    assert!(hosts.iter().any(|h| a.url.starts_with(h)), "{}", a.url);
                    assert_eq!(a.sha256.len(), 64, "{}", a.url);
                    assert!(
                        a.sha256
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    );
                    assert!(a.size > 0 && !a.bin.is_empty());
                }
            }
        }
        let names: std::collections::HashSet<_> = crate::catalog::all().map(|s| s.name).collect();
        assert_eq!(
            names.len(),
            crate::catalog::all().count(),
            "이름(설치 폴더)이 겹치면 안 된다"
        );
        assert!(
            crate::catalog::ADAPTERS.iter().all(|a| !SERVERS
                .iter()
                .any(|s| s.languages.is_empty() || s.name == a.name)),
            "어댑터는 언어 서버로 띄우지 않는다(SERVERS에 없다)"
        );
        assert_eq!(for_language("cpp").map(|s| s.name), Some("clangd"));
        assert_eq!(for_language("xml").map(|s| s.name), Some("lemminx"));
        assert_eq!(
            for_language("java").map(|s| s.name),
            Some("jdtls"),
            "주 서버"
        );
        let java: Vec<_> = crate::catalog::servers_for("java")
            .map(|s| s.name)
            .collect();
        assert_eq!(java, ["jdtls", "spring-boot", "ferrite-egov"]);
        assert_eq!(
            for_language("spring-boot-properties-yaml").map(|s| s.name),
            Some("spring-boot")
        );
        assert!(for_language("toml").is_none());
    }

    #[test]
    fn npm_실행_대상은_이_플랫폼_이름으로_바꾼다() {
        let bin = npm_bin("node_modules/@x/x-{platform}-{arch}/lib/tsc{exe}");
        let want = match (std::env::consts::OS, std::env::consts::ARCH) {
            ("windows", "x86_64") => "node_modules/@x/x-win32-x64/lib/tsc.exe",
            ("macos", "aarch64") => "node_modules/@x/x-darwin-arm64/lib/tsc",
            ("linux", "x86_64") => "node_modules/@x/x-linux-x64/lib/tsc",
            _ => return,
        };
        assert_eq!(bin, want);
        let ts = for_language("typescript").expect("TypeScript 서버");
        assert_eq!(for_language("javascript").map(|s| s.name), Some(ts.name));
        assert!(matches!(ts.source, Source::Npm { folder: None, .. }));
    }

    #[test]
    fn 같은_꾸러미의_서버들은_한_폴더를_같이_쓰고_마지막에_지운다() {
        let root = temp_root("npm-shared");
        let [html, css] = ["html", "css"].map(|l| for_language(l).expect("서버"));
        assert_eq!(folder(html), folder(css));
        // npm 설치 뒤의 모습: 같은 버전 폴더에 서버마다 실행 대상과 기록.
        let dir = version_dir(&root, html);
        for server in [html, css] {
            let Source::Npm { bin, .. } = server.source else {
                unreachable!()
            };
            let bin = npm_bin(bin);
            fs::create_dir_all(dir.join(&bin).parent().unwrap()).unwrap();
            fs::write(dir.join(&bin), "//").unwrap();
            fs::write(dir.join(record(server)), &bin).unwrap();
        }
        assert!(installed(&root, html).is_some() && installed(&root, css).is_some());
        assert_ne!(
            installed(&root, html).unwrap().bin,
            installed(&root, css).unwrap().bin
        );
        uninstall(&root, html).unwrap();
        assert!(installed(&root, html).is_none());
        assert!(installed(&root, css).is_some(), "다른 서버의 설치는 남는다");
        uninstall(&root, css).unwrap();
        assert!(
            !root.join(folder(css)).exists(),
            "마지막 서버를 지우면 폴더도 지운다"
        );
        uninstall(&root, css).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn zip은_해시가_맞을_때만_풀고_설치_기록을_남긴다() {
        let root = temp_root("zip");
        let bytes = zip_bytes(&[("pkg/bin/test-ls", b"#!bin"), ("pkg/lib/data.txt", b"x")]);
        let server = test_server(String::new(), &bytes, Archive::Zip, "pkg/bin/test-ls");
        let archive = root.join("download.zip");

        fs::write(&archive, b"tampered").unwrap();
        let err = install_from_files(&root, &server, std::slice::from_ref(&archive)).unwrap_err();
        assert!(matches!(err, InstallError::MissingFiles(_)), "{err}");
        assert_eq!(
            installed(&root, &server),
            None,
            "해시가 맞지 않으면 설치로 치지 않는다"
        );

        fs::write(&archive, &bytes).unwrap();
        install_from_files(&root, &server, std::slice::from_ref(&archive)).unwrap();
        let found = installed(&root, &server).unwrap();
        assert_eq!(found.version, "2.0");
        assert!(found.bin.ends_with("pkg/bin/test-ls"));
        assert!(
            found
                .bin
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("lib/data.txt")
                .is_file()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&found.bin).unwrap().permissions().mode() & 0o111,
                0o111
            );
        }
        let cmd = command(&root, &server, &root).unwrap().unwrap();
        assert_eq!(cmd.program, found.bin, "PATH보다 설치본을 먼저 쓴다");
        assert_eq!(cmd.args, ["--stdio"]);

        uninstall(&root, &server).unwrap();
        assert_eq!(installed(&root, &server), None);
        assert!(
            command(&root, &server, &root).is_none(),
            "PATH에도 없으면 None"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 예전_버전은_업데이트로_보이고_새로_설치하면_치운다() {
        let root = temp_root("update");
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(b"server binary").unwrap();
        let bytes = gz.finish().unwrap();
        let server = test_server(String::new(), &bytes, Archive::Gz, "test-ls");

        let old = root.join("test-ls/1.0");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("old-bin"), b"").unwrap();
        fs::write(old.join(RECORD), "old-bin").unwrap();
        let found = installed(&root, &server).unwrap();
        assert!(found.is_outdated(&server));

        let archive = root.join("download.gz");
        fs::write(&archive, &bytes).unwrap();
        install_from_files(&root, &server, std::slice::from_ref(&archive)).unwrap();
        let found = installed(&root, &server).unwrap();
        assert!(!found.is_outdated(&server));
        assert_eq!(fs::read(&found.bin).unwrap(), b"server binary");
        assert!(!old.exists(), "새 버전을 설치하면 예전 버전을 지운다");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 내려받기는_진행률을_알리고_크기를_넘으면_검증에서_막는다() {
        let payload = b"plain script".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/test-ls.phar", listener.local_addr().unwrap());
        // 두 번 응답한다: 정상 본문, 그다음 목록보다 긴 본문.
        let served = payload.clone();
        let server_thread = thread::spawn(move || {
            for body in [served.clone(), [served, b"-extra".to_vec()].concat()] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        let root = temp_root("fetch");
        let server = test_server(url, &payload, Archive::Plain, "test-ls.phar");
        let agent: Agent = Agent::config_builder().build().into();

        let mut seen = Vec::new();
        install_with(&agent, &root, &server, &mut |done, total| {
            seen.push((done, total))
        })
        .unwrap();
        assert_eq!(
            seen.last(),
            Some(&(payload.len() as u64, payload.len() as u64))
        );
        assert_eq!(
            fs::read(installed(&root, &server).unwrap().bin).unwrap(),
            payload
        );
        assert!(
            !root.join("test-ls/2.0.download").exists(),
            "내려받은 임시 파일은 지운다"
        );

        let err = install_with(&agent, &root, &server, &mut |_, _| {}).unwrap_err();
        assert!(matches!(err, InstallError::Checksum { .. }), "{err}");
        server_thread.join().unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 잠깐의_서버_오류와_끊김은_다시_받고_그_밖의_오류는_바로_알린다() {
        let payload = b"adapter zip".to_vec();
        let size = payload.len() as u64;
        let root = temp_root("retry");
        fs::create_dir_all(&root).unwrap();
        let dest = root.join("a.zip");
        // 시험은 로컬 서버라 시스템의 프록시를 거치지 않는다.
        let agent: Agent = Agent::config_builder().proxy(None).build().into();
        // 차례로 답하는 서버에서 받는다. (결과, 받은 요청 수)를 돌려준다.
        let get = |answers: Vec<String>| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/a.zip", listener.local_addr().unwrap());
            let served = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = served.clone();
            thread::spawn(move || {
                for answer in answers {
                    let (mut stream, _) = listener.accept().unwrap();
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut reader = BufReader::new(&stream);
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap() > 2 {
                        line.clear();
                    }
                    stream.write_all(answer.as_bytes()).unwrap();
                }
            });
            let result = fetch_retrying(
                &agent,
                &url,
                size,
                &dest,
                &[Duration::ZERO; 3],
                &mut |_, _| {},
            );
            (result, served.load(std::sync::atomic::Ordering::SeqCst))
        };
        let status = |code: &str| {
            format!("HTTP/1.1 {code}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        };
        let body = |text: &str| {
            format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n{text}")
        };
        let whole = body(std::str::from_utf8(&payload).unwrap());

        // 504, 받다 만 본문 뒤에 다시 받아 온전한 파일만 남는다(앞에 받던 것이 섞이지 않는다).
        let (result, requests) = get(vec![
            status("504 Gateway Timeout"),
            body("adapt"),
            whole.clone(),
        ]);
        result.unwrap();
        assert_eq!(requests, 3);
        assert_eq!(fs::read(&dest).unwrap(), payload);

        // 정한 횟수를 넘으면 마지막 오류를 알린다.
        let (result, requests) = get(vec![status("503 Service Unavailable"); 5]);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("503"), "{error}");
        assert_eq!(requests, 4, "처음과 다시 세 번");

        // 없는 파일은 다시 물어도 같다.
        let (result, requests) = get(vec![status("404 Not Found"), whole]);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("404"), "{error}");
        assert_eq!(requests, 1);

        // 인터넷이 없을 때의 오류와 시간 초과는 기다리지 않는다.
        assert!(!is_transient(&ureq::Error::HostNotFound));
        assert!(!is_transient(&ureq::Error::Io(
            io::ErrorKind::ConnectionRefused.into()
        )));
        assert!(is_transient(&ureq::Error::Io(
            io::ErrorKind::ConnectionReset.into()
        )));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 파일_내려받기는_해시가_맞을_때만_남긴다() {
        let payload = b"template zip".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/template.zip", listener.local_addr().unwrap());
        let served = payload.clone();
        let server_thread = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                write!(
                    stream,
                    "HTTP/1.1 200 OK
Content-Length: {}
Connection: close

",
                    served.len()
                )
                .unwrap();
                stream.write_all(&served).unwrap();
            }
        });
        let root = temp_root("download");
        let agent: Agent = Agent::config_builder().build().into();
        let size = payload.len() as u64;

        let dest = root.join("cache/template.zip");
        let mut seen = None;
        download_with(
            &agent,
            &url,
            size,
            &sha256(&payload),
            &dest,
            &mut |done, total| seen = Some((done, total)),
        )
        .unwrap();
        assert_eq!(seen, Some((size, size)));
        assert_eq!(fs::read(&dest).unwrap(), payload);
        assert!(!root.join("cache/template.zip.download").exists());

        let other = root.join("cache/other.zip");
        let err = download_with(&agent, &url, size, &sha256(b"else"), &other, &mut |_, _| {})
            .unwrap_err();
        assert!(matches!(err, InstallError::Checksum { .. }), "{err}");
        assert!(!other.exists(), "해시가 다르면 남기지 않는다");
        assert!(!root.join("cache/other.zip.download").exists());
        server_thread.join().unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 런타임이_필요한_서버는_런타임으로_실행하고_없으면_이유를_알린다() {
        let root = temp_root("runtime");
        let mut server = test_server(String::new(), b"<?php", Archive::Plain, "tool.phar");
        let archive = root.join("tool.phar");
        fs::write(&archive, b"<?php").unwrap();
        install_from_files(&root, &server, std::slice::from_ref(&archive)).unwrap();

        // 어느 PC에나 있는 프로그램을 런타임 삼아 확인한다.
        let shell = if cfg!(windows) { "cmd" } else { "sh" };
        server.launch = Launch::Runtime(shell);
        let cmd = command(&root, &server, &root).unwrap().unwrap();
        assert_eq!(cmd.program, find_program(shell).unwrap());
        assert!(cmd.args[0].ends_with("tool.phar"));
        assert_eq!(cmd.args[1], "--stdio");

        server.launch = Launch::Runtime("ferrite-test-runtime");
        let err = command(&root, &server, &root).unwrap().unwrap_err();
        assert!(err.contains("ferrite-test-runtime"), "{err}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 여러_파일을_모두_풀고_별표_이름을_실제_jar로_기록한다() {
        let root = temp_root("multi");
        let launcher = b"launcher";
        let mut header = tar::Header::new_gnu();
        header.set_size(launcher.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        builder
            .append_data(
                &mut header,
                "plugins/org.eclipse.equinox.launcher_1.7.0.v2026.jar",
                &launcher[..],
            )
            .unwrap();
        let tar_gz = builder.into_inner().unwrap().finish().unwrap();
        let agent = b"lombok agent";
        let server = server_with(vec![
            test_asset(
                "https://example.invalid/server.tar.gz".into(),
                &tar_gz,
                Archive::TarGz,
                "plugins/org.eclipse.equinox.launcher_*.jar",
            ),
            test_asset(
                "https://example.invalid/lombok-1.0.jar".into(),
                agent,
                Archive::Plain,
                "lombok.jar",
            ),
        ]);
        let (tar_file, jar_file) = (root.join("a.bin"), root.join("b.bin"));
        fs::write(&tar_file, &tar_gz).unwrap();
        fs::write(&jar_file, agent).unwrap();

        let err = install_from_files(&root, &server, std::slice::from_ref(&tar_file)).unwrap_err();
        assert!(
            matches!(&err, InstallError::MissingFiles(names) if names == "lombok-1.0.jar"),
            "{err}"
        );
        // 파일 이름·순서와 상관없이 해시로 짝을 찾는다.
        install_from_files(&root, &server, &[jar_file, tar_file]).unwrap();
        let found = installed(&root, &server).unwrap();
        assert!(
            found
                .bin
                .ends_with("plugins/org.eclipse.equinox.launcher_1.7.0.v2026.jar")
        );
        assert_eq!(fs::read(found.dir.join("lombok.jar")).unwrap(), agent);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn jdtls는_프로젝트마다_다른_작업_폴더로_띄운다() {
        let root = temp_root("jdtls");
        let mut server = test_server(String::new(), b"jar", Archive::Plain, "launcher.jar");
        server.launch = Launch::Jdtls;
        let file = root.join("launcher.jar");
        fs::write(&file, b"jar").unwrap();
        install_from_files(&root, &server, std::slice::from_ref(&file)).unwrap();

        let data_of = |project: &str| {
            command(&root, &server, Path::new(project))
                .unwrap()
                .map(|cmd| {
                    let at = cmd.args.iter().position(|a| a == "-data").unwrap();
                    PathBuf::from(&cmd.args[at + 1])
                })
        };
        match (data_of("/work/egov-portal"), data_of("/work/other")) {
            (Ok(a), Ok(b)) => {
                assert!(a.starts_with(root.join(WORKSPACES).join("test-ls")));
                assert!(
                    a.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("egov-portal-")
                );
                assert_ne!(a, b);
            }
            // 이 PC에 Java 21 이상이 없으면 이유를 알려야 한다.
            (Err(e), _) | (_, Err(e)) => assert!(e.contains("21"), "{e}"),
        }
        fs::remove_dir_all(&root).unwrap();
    }
}
