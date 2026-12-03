//! 디버그(열린 Rust 파일)와 실행 구성이 고를 Cargo 실행 파일을 찾는다. `cargo metadata`를 돌리지 않고 Cargo.toml만
//! 읽는다(목록을 열 때 화면 스레드에서 부른다).

use std::path::{Path, PathBuf};

use toml::{Table, Value};

/// 패키지의 실행 파일 하나.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bin {
    pub name: String,
    /// 소스 파일(`src/main.rs`, `src/bin/이름.rs` 등).
    source: PathBuf,
    pub package: String,
    /// 패키지의 폴더.
    pub dir: PathBuf,
    /// 작업 공간의 폴더(묶는 것이 없으면 패키지 폴더). 빌드 결과(`target`)가 여기 생긴다.
    pub workspace: PathBuf,
}

impl Bin {
    /// `dir`에서 돌리는 `cargo build`·`cargo run`이 이것만 고르게 하는 인자.
    pub fn select(&self, dir: &Path) -> String {
        if self.dir == dir {
            format!("--bin {}", self.name)
        } else {
            format!("-p {} --bin {}", self.package, self.name)
        }
    }

    /// `file`이 이 실행 파일만의 소스인지: 그 소스 파일이거나, `src/bin/이름/main.rs` 옆의 모듈.
    fn owns(&self, file: &Path) -> bool {
        file == self.source
            || self.source.file_name().is_some_and(|n| n == "main.rs")
                && self
                    .source
                    .parent()
                    .is_some_and(|dir| dir != self.dir.join("src") && file.starts_with(dir))
    }
}

/// `file`로 띄울 실행 파일. 파일이 든 패키지(파일 폴더부터 `root`까지 올라가며 Cargo.toml이 있는 첫 폴더)의 것을
/// 찾고, 파일이 한 실행 파일의 소스면 그것만 준다. 라이브러리 패키지나 묶기만 하는 작업 공간의 파일이면 그 작업
/// 공간의 실행 파일들이다. `file`이 없거나 `root` 밖(의존 패키지의 소스)이면 `root`의 것이다.
pub fn bins(root: &Path, file: Option<&Path>) -> Vec<Bin> {
    let start = file
        .and_then(Path::parent)
        .filter(|dir| dir.starts_with(root))
        .unwrap_or(root);
    let Some((dir, manifest)) = start
        .ancestors()
        .take_while(|dir| dir.starts_with(root))
        .find_map(|dir| Some((dir, read(dir)?)))
    else {
        return Vec::new();
    };
    let workspace = workspace_of(dir, &manifest);
    let mut own = package_bins(dir, &manifest, &workspace);
    if let Some(i) = file.and_then(|file| own.iter().position(|bin| bin.owns(file))) {
        return vec![own.swap_remove(i)];
    }
    if own.is_empty() {
        own = members(&workspace)
            .iter()
            .filter_map(|dir| Some(package_bins(dir, &read(dir)?, &workspace)))
            .flatten()
            .collect();
    }
    own
}

/// `file`의 테스트가 결과에 남는 묶음(`test_report::cargo`의 꼴, 파일의 모듈까지). 파일이 든 패키지에서 통합 테스트
/// (`tests/`), 실행 파일, 라이브러리의 차례로 고른다. 라이브러리와 실행 파일이 함께 쓰는 모듈은 라이브러리의 것으로 본다.
pub fn test_suite(file: &Path) -> Option<String> {
    use crate::test_report::cargo::head;
    let (dir, manifest) = file
        .ancestors()
        .skip(1)
        .find_map(|dir| Some((dir, read(dir)?)))?;
    let package = manifest.get("package")?.get("name")?.as_str()?;
    // `base` 폴더 아래 모듈들을 앞부분에 잇는다(`a/b.rs`·`a/b/mod.rs` → `a::b`).
    let with_modules = |head: String, base: &Path| {
        let relative = file.strip_prefix(base).ok()?.with_extension("");
        let mut suite = head;
        let parts: Vec<_> = relative.iter().filter_map(|p| p.to_str()).collect();
        for (i, part) in parts.iter().enumerate() {
            let last = i + 1 == parts.len();
            if !(last && (*part == "mod" || i == 0 && matches!(*part, "lib" | "main"))) {
                suite.push_str("::");
                suite.push_str(part);
            }
        }
        Some(suite)
    };
    let tests = dir.join("tests");
    if let Ok(relative) = file.strip_prefix(&tests) {
        let first = relative.iter().next()?.to_str()?;
        return match first.strip_suffix(".rs") {
            Some(name) => Some(head(package, "test", name)),
            // `tests/이름/main.rs`와 그 옆의 모듈. `main.rs`가 없으면 함께 쓰는 모듈이라 저만의 테스트가 없다.
            None => tests
                .join(first)
                .join("main.rs")
                .is_file()
                .then(|| with_modules(head(package, "test", first), &tests.join(first)))
                .flatten(),
        };
    }
    let src = dir.join("src");
    let bins = package_bins(dir, &manifest, dir);
    if let Some(bin) = bins.iter().find(|bin| bin.owns(file)) {
        let name = head(package, "bin", &bin.name);
        return if file == bin.source {
            Some(name)
        } else {
            with_modules(name, bin.source.parent()?)
        };
    }
    if !file.starts_with(&src) {
        return None;
    }
    if src.join("lib.rs").is_file() {
        return with_modules(package.to_owned(), &src);
    }
    with_modules(head(package, "bin", &bins.first()?.name), &src)
}

/// 이름이 `package`인 패키지의 폴더. `dir`에서 돌린 cargo가 보는 작업 공간에서 찾는다.
pub fn package_dir(dir: &Path, package: &str) -> Option<PathBuf> {
    let (base, manifest) = dir.ancestors().find_map(|dir| Some((dir, read(dir)?)))?;
    members(&workspace_of(base, &manifest))
        .into_iter()
        .chain([base.to_path_buf()])
        .find(|dir| {
            read(dir)
                .and_then(|m| Some(m.get("package")?.get("name")?.as_str()? == package))
                .unwrap_or(false)
        })
}

fn read(dir: &Path) -> Option<Table> {
    let text = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    toml::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// 패키지가 든 작업 공간의 폴더. cargo처럼 위로 올라가며(연 폴더 밖까지) `[workspace]`가 있고 이 패키지를 빼지
/// (`exclude`) 않은 첫 폴더를 찾는다.
fn workspace_of(dir: &Path, manifest: &Table) -> PathBuf {
    if manifest.contains_key("workspace") {
        return dir.to_path_buf();
    }
    dir.ancestors()
        .skip(1)
        .find(|above| {
            read(above)
                .as_ref()
                .and_then(|manifest| manifest.get("workspace"))
                .is_some_and(|workspace| !excluded(above, workspace, dir))
        })
        .unwrap_or(dir)
        .to_path_buf()
}

fn strings<'a>(table: &'a Value, key: &str) -> impl Iterator<Item = &'a str> + use<'a> {
    table
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

/// `exclude`에 든 폴더인지. `members`에 글자 그대로 적은 것은 빼지 않는다(cargo와 같다).
fn excluded(base: &Path, workspace: &Value, dir: &Path) -> bool {
    let listed = |key| strings(workspace, key).any(|path| dir.starts_with(base.join(path)));
    listed("exclude") && !listed("members")
}

/// 작업 공간의 패키지 폴더: 그 폴더 자체와 `members`(글롭은 폴더 이름마다 맞춘다).
/// ponytail: 경로 의존으로 저절로 드는 패키지는 보지 않는다. 필요하면 `cargo metadata`를 따로 돌려 읽는다.
fn members(base: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![base.to_path_buf()];
    if let Some(workspace) = read(base).as_ref().and_then(|m| m.get("workspace")) {
        dirs.extend(
            strings(workspace, "members")
                .flat_map(|pattern| expand(base, pattern))
                .filter(|dir| !excluded(base, workspace, dir)),
        );
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

fn expand(base: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut dirs = vec![base.to_path_buf()];
    for part in pattern.split('/').filter(|p| !p.is_empty() && *p != ".") {
        dirs = if part.contains(['*', '?', '[']) {
            let Ok(glob) = globset::Glob::new(part).map(|g| g.compile_matcher()) else {
                return Vec::new();
            };
            dirs.iter()
                .flat_map(|dir| children(dir))
                .filter(|path| path.file_name().is_some_and(|name| glob.is_match(name)))
                .collect()
        } else {
            dirs.iter().map(|dir| dir.join(part)).collect()
        };
    }
    dirs
}

/// 폴더 안의 것들(이름 차례).
fn children(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    paths
}

/// 패키지의 실행 파일: `[[bin]]`에 적은 것과 저절로 드는 것(`src/main.rs`, `src/bin/`). `default-run`이 맨 앞이다.
fn package_bins(dir: &Path, manifest: &Table, workspace: &Path) -> Vec<Bin> {
    // 이름은 셸 명령과 경로에 들어간다. cargo가 받지 않는 글자가 든 것은 뺀다.
    let valid = |name: &&str| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    let Some(package) = manifest.get("package") else {
        return Vec::new();
    };
    let Some(package_name) = package.get("name").and_then(Value::as_str).filter(valid) else {
        return Vec::new();
    };
    let main = dir.join("src/main.rs");
    let in_bin = dir.join("src/bin");
    let mut found: Vec<(String, PathBuf)> = manifest
        .get("bin")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|bin| {
            let name = bin.get("name").and_then(Value::as_str)?;
            let source = match bin.get("path").and_then(Value::as_str) {
                Some(path) => dir.join(path),
                None => [
                    in_bin.join(format!("{name}.rs")),
                    in_bin.join(name).join("main.rs"),
                ]
                .into_iter()
                .find(|path| path.is_file())
                .unwrap_or_else(|| main.clone()),
            };
            Some((name.to_owned(), source))
        })
        .collect();
    if package.get("autobins").and_then(Value::as_bool) != Some(false) {
        let listed = children(&in_bin).into_iter().filter_map(|path| {
            let name = path.file_name()?.to_str()?;
            if path.is_dir() {
                Some((name.to_owned(), path.join("main.rs")))
            } else {
                Some((name.strip_suffix(".rs")?.to_owned(), path.clone()))
            }
        });
        let automatic: Vec<_> = std::iter::once((package_name.to_owned(), main.clone()))
            .chain(listed)
            .filter(|(name, source)| {
                source.is_file() && !found.iter().any(|(n, s)| n == name || s == source)
            })
            .collect();
        found.extend(automatic);
    }
    let default = package.get("default-run").and_then(Value::as_str);
    found.sort_by_key(|(name, _)| Some(name.as_str()) != default);
    found
        .into_iter()
        .filter(|(name, _)| valid(&name.as_str()))
        .map(|(name, source)| Bin {
            name,
            source,
            package: package_name.to_owned(),
            dir: dir.to_path_buf(),
            workspace: workspace.to_path_buf(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("ferrite-cargo-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (file, text) in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        root
    }

    fn names(root: &Path, file: &str) -> Vec<String> {
        bins(root, Some(&root.join(file)))
            .into_iter()
            .map(|bin| bin.name)
            .collect()
    }

    #[test]
    fn 열린_파일의_패키지에서_실행_파일을_찾는다() {
        let root = project(
            "package",
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"app\"\ndefault-run = \"server\"\n\
                     [[bin]]\nname = \"renamed\"\npath = \"src/bin/old.rs\"\n\
                     [[bin]]\nname = \"a&b\"\npath = \"src/x.rs\"\n",
                ),
                ("src/main.rs", ""),
                ("src/bin/old.rs", ""),
                ("src/bin/server/main.rs", ""),
                ("src/bin/notes.txt", ""),
            ],
        );
        // 여러 실행 파일이 함께 쓰는 모듈이면 모두(default-run 먼저). 이름을 바꾼 것은 한 번만 나온다.
        assert_eq!(names(&root, "src/util.rs"), ["server", "renamed", "app"]);
        // 한 실행 파일의 소스면 그것만.
        assert_eq!(names(&root, "src/main.rs"), ["app"]);
        assert_eq!(names(&root, "src/bin/old.rs"), ["renamed"]);
        assert_eq!(names(&root, "src/bin/server/routes.rs"), ["server"]);
        // 의존 패키지의 소스(연 폴더 밖)면 연 폴더의 것.
        let outside = std::env::temp_dir().join("registry/src/lib.rs");
        assert_eq!(bins(&root, Some(&outside)).len(), 3);
        // autobins를 끄면 적은 것만.
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"app\"\nautobins = false\n[[bin]]\nname = \"server\"\n",
        )
        .unwrap();
        assert_eq!(names(&root, "src/util.rs"), ["server"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 라이브러리의_파일이면_작업_공간의_실행_파일들을_찾는다() {
        let package = |name: &str| format!("[package]\nname = \"{name}\"\n");
        let root = project(
            "workspace",
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"crates/*\", \"tools/gen\"]\nexclude = [\"crates/old\", \"tools\"]\n",
                ),
                ("crates/core/Cargo.toml", &package("core")),
                ("crates/core/src/lib.rs", ""),
                ("crates/cli/Cargo.toml", &package("cli")),
                ("crates/cli/src/main.rs", ""),
                ("crates/old/Cargo.toml", &package("old")),
                ("crates/old/src/main.rs", ""),
                ("tools/gen/Cargo.toml", &package("gen")),
                ("tools/gen/src/main.rs", ""),
                ("web/app.js", ""),
            ],
        );
        for file in ["crates/core/src/lib.rs", "build.rs"] {
            assert_eq!(names(&root, file), ["cli", "gen"], "{file}");
        }
        let at = |root: &Path, file: &str| bins(root, Some(&root.join(file))).remove(0);
        assert_eq!(at(&root, "crates/cli/src/main.rs").workspace, root);
        assert_eq!(
            at(&root, "tools/gen/src/main.rs").workspace,
            root,
            "members에 적은 것은 exclude보다 먼저다"
        );
        let old = at(&root, "crates/old/src/main.rs");
        assert_eq!(old.workspace, old.dir, "뺀 패키지는 따로 선다");
        let found = |from: &str, package: &str| package_dir(&root.join(from), package);
        assert_eq!(found("", "cli"), Some(root.join("crates/cli")));
        assert_eq!(
            found("crates/core/src", "gen"),
            Some(root.join("tools/gen"))
        );
        assert_eq!(found("crates/old", "old"), Some(root.join("crates/old")));
        assert_eq!(found("", "old"), None, "뺀 패키지");
        // 패키지 폴더만 열어도 작업 공간은 그 위에서 찾는다.
        assert_eq!(at(&root.join("crates/cli"), "src/main.rs").workspace, root);
        // Cargo 프로젝트가 아닌 폴더.
        assert!(bins(&root.join("web"), None).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 파일의_테스트가_남을_묶음을_안다() {
        let root = project(
            "suite",
            &[
                ("Cargo.toml", "[package]\nname = \"my-app\"\n"),
                ("src/lib.rs", ""),
                ("src/main.rs", ""),
                ("src/bin/tool/main.rs", ""),
                ("tests/big/main.rs", ""),
                ("only/Cargo.toml", "[package]\nname = \"only\"\n"),
                ("only/src/main.rs", ""),
            ],
        );
        let suite = |file: &str| test_suite(&root.join(file));
        for (file, expected) in [
            ("src/lib.rs", "my-app"),
            ("src/calc.rs", "my-app::calc"),
            ("src/calc/mod.rs", "my-app::calc"),
            ("src/calc/tests.rs", "my-app::calc::tests"),
            ("src/main.rs", "my-app(bin my-app)"),
            ("src/bin/tool/main.rs", "my-app(bin tool)"),
            ("src/bin/tool/args.rs", "my-app(bin tool)::args"),
            ("tests/it.rs", "my-app(test it)"),
            ("tests/big/main.rs", "my-app(test big)"),
            ("tests/big/part.rs", "my-app(test big)::part"),
            ("only/src/calc.rs", "only(bin only)::calc"),
        ] {
            assert_eq!(suite(file).as_deref(), Some(expected), "{file}");
        }
        assert_eq!(suite("tests/common/mod.rs"), None, "함께 쓰는 모듈");
        assert_eq!(suite("build.rs"), None);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
