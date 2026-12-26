//! Virtual paths are approved before resolving them. Only local dependency sources are used.
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};
use tokio::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

pub(super) fn is_virtual(path: &str) -> bool {
    matches!(
        path.split_once(':'),
        Some(("cargo" | "go" | "npm" | "py" | "bin", _))
    )
}

/// One cache per registry root. Keep resolved paths, never dependency contents.
#[derive(Default)]
pub(super) struct Cache(tokio::sync::Mutex<Lookups>);

#[derive(Default)]
struct Lookups {
    inputs: Vec<Option<(SystemTime, u64)>>,
    paths: std::collections::HashMap<String, PathBuf>,
}

impl Cache {
    async fn package(&self, root: &Path, scheme: &str, name: &str) -> Result<PathBuf> {
        let mut cache = self.0.lock().await;
        let inputs = root
            .ancestors()
            .flat_map(|dir| {
                [
                    "Cargo.toml",
                    "Cargo.lock",
                    ".cargo/config.toml",
                    "go.mod",
                    "go.sum",
                    "go.work",
                    "go.work.sum",
                ]
                .map(|file| {
                    let meta = dir.join(file).metadata().ok()?;
                    Some((meta.modified().ok()?, meta.len()))
                })
            })
            .collect::<Vec<_>>();
        if cache.inputs != inputs {
            cache.paths.clear();
            cache.inputs = inputs;
        }
        let key = format!("{scheme}:{name}");
        if let Some(path) = cache.paths.get(&key).filter(|p| p.exists()) {
            return Ok(path.clone());
        }
        let path = match scheme {
            "cargo" => cargo(root, name).await?,
            "go" => go(root, name).await?,
            _ => unreachable!(),
        };
        if path.exists() {
            cache.paths.insert(key, path.clone());
        }
        Ok(path)
    }

    pub(super) async fn resolve(&self, root: &Path, path: &str) -> Result<PathBuf> {
        let (scheme, spec) = path.split_once(':').context("missing dependency prefix")?;
        ensure!(
            !spec.contains(['\\', ':', '\0'])
                && spec.split('/').all(|p| !matches!(p, "" | "." | "..")),
            "expected a dependency name and optional relative path"
        );
        let (name, rest) = spec.split_once('/').unwrap_or((spec, ""));
        let file = match scheme {
            "cargo" => with_tail(self.package(root, scheme, name).await?, rest),
            "go" => self.package(root, scheme, spec).await?,
            "npm" => {
                let (package, tail) = if name.starts_with('@') {
                    let (pkg, tail) = rest.split_once('/').unwrap_or((rest, ""));
                    ensure!(name.len() > 1 && !pkg.is_empty(), "use npm:@scope/package");
                    (&spec[..name.len() + 1 + pkg.len()], tail)
                } else {
                    (name, rest)
                };
                let dir = root
                    .ancestors()
                    .map(|dir| dir.join("node_modules").join(package))
                    .find(|p| p.is_dir())
                    .context("package not found in node_modules")?;
                with_tail(dir, tail)
            }
            "py" => with_tail(python(root, name).await?, rest),
            "bin" => {
                ensure!(rest.is_empty(), "use bin:command");
                executable(root, name)?
            }
            _ => bail!("unknown dependency prefix"),
        };
        ensure!(file.exists(), "{path} not found at {}", file.display());
        Ok(file)
    }
}

// Keep the toolchain invocation independent of the requested name and never run a shell.
async fn output(root: &Path, cmd: &mut Command) -> Result<Vec<u8>> {
    let program = cmd.as_std().get_program().to_string_lossy().into_owned();
    cmd.current_dir(root)
        .stdin(Stdio::null())
        .env("RUSTUP_AUTO_INSTALL", "0");
    crate::process::detach_terminal(cmd.as_std_mut());
    let out = tokio::time::timeout(Duration::from_secs(20), cmd.kill_on_drop(true).output())
        .await
        .with_context(|| format!("{program} dependency lookup timed out"))?
        .with_context(|| format!("running {program} for dependency lookup"))?;
    ensure!(
        out.status.success(),
        "{program} dependency lookup failed: {}",
        super::clip(String::from_utf8_lossy(&out.stderr).trim(), 1000)
    );
    Ok(out.stdout)
}

async fn cargo(root: &Path, name: &str) -> Result<PathBuf> {
    let host = output(root, Command::new("rustc").arg("-vV")).await?;
    let host = std::str::from_utf8(&host)?
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .context("unknown Rust host")?;
    let data = output(
        root,
        Command::new("cargo")
            .args([
                "metadata",
                "--locked",
                "--offline",
                "--format-version",
                "1",
                "--filter-platform",
                host,
            ])
            .env("RUSTC_WRAPPER", "")
            .env("RUSTC_WORKSPACE_WRAPPER", ""),
    )
    .await?;
    cargo_package(&serde_json::from_slice(&data)?, name)
}

fn cargo_package(data: &Value, name: &str) -> Result<PathBuf> {
    let (name, version) = name
        .split_once('@')
        .map_or((name, None), |(n, v)| (n, Some(v)));
    let mut hits = Vec::new();
    for p in data["packages"]
        .as_array()
        .context("invalid Cargo metadata")?
    {
        let Some(package) = p["name"].as_str() else {
            continue;
        };
        if (package == name || package.replace('-', "_") == name)
            && version.is_none_or(|v| p["version"] == v)
        {
            let manifest = p["manifest_path"].as_str().context("no manifest path")?;
            hits.push((
                p["version"].as_str().unwrap_or_default(),
                Path::new(manifest),
            ));
        }
    }
    match hits.as_slice() {
        [] => bail!("no matching Cargo package for {name} on this platform"),
        [(_, file)] => Ok(file.parent().context("invalid manifest path")?.to_owned()),
        _ => bail!(
            "ambiguous crate; use cargo:{name}@version or a path: {}",
            hits.iter()
                .map(|(v, p)| format!("{v} ({})", p.display()))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

async fn go(root: &Path, spec: &str) -> Result<PathBuf> {
    let data = output(
        root,
        Command::new("go")
            .args(["list", "-mod=readonly", "-m", "-json", "all"])
            .env("GOPROXY", "off")
            .env("GONOPROXY", "none")
            .env("GOSUMDB", "off")
            .env("GOTOOLCHAIN", "local")
            .env("GOFLAGS", ""),
    )
    .await?;
    go_package(&data, spec)
}

fn go_package(data: &[u8], spec: &str) -> Result<PathBuf> {
    let mut best = None;
    for item in serde_json::Deserializer::from_slice(data).into_iter::<Value>() {
        let module = item?;
        let name = module["Path"].as_str().context("missing Go module path")?;
        if let Some(rest) = spec.strip_prefix(name)
            && (rest.is_empty() || rest.starts_with('/'))
            && best.as_ref().is_none_or(|(len, _)| name.len() > *len)
        {
            let dir = module["Replace"]["Dir"]
                .as_str()
                .or_else(|| module["Dir"].as_str());
            best = Some((
                name.len(),
                dir.map(|d| with_tail(PathBuf::from(d), rest.trim_start_matches('/'))),
            ));
        }
    }
    best.context("no matching Go module")?
        .1
        .context("Go module source not cached locally")
}

fn python_module(dir: &Path, module: &str) -> Option<PathBuf> {
    let path = dir.join(module);
    [
        path.clone(),
        path.with_extension("py"),
        path.with_extension("pyi"),
    ]
    .into_iter()
    .find(|p| p.exists())
}

async fn python(root: &Path, name: &str) -> Result<PathBuf> {
    ensure!(
        name.split('.').all(|s| !s.is_empty()),
        "invalid Python module"
    );
    let module = name.replace('.', "/");
    let mut envs = vec![root.join(".venv")];
    if let Some(env) = std::env::var_os("VIRTUAL_ENV") {
        envs.push(root.join(env));
    }
    for env in envs {
        let mut dirs = vec![env.join("Lib/site-packages")];
        if let Ok(lib) = std::fs::read_dir(env.join("lib")) {
            dirs.extend(
                lib.flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with("python"))
                    .map(|e| e.path().join("site-packages")),
            );
        }
        for dir in dirs {
            if let Some(path) = python_module(&dir, &module) {
                return Ok(path);
            }
        }
    }
    // Isolated startup skips project imports, sitecustomize and executable .pth files.
    let code = "import sysconfig,site; print(*[sysconfig.get_path(k) for k in ('stdlib','purelib','platlib')],site.getusersitepackages(),*site.getsitepackages(),sep='\\n')";
    let dirs = output(root, Command::new("python3").args(["-I", "-S", "-c", code])).await?;
    std::str::from_utf8(&dirs)?
        .lines()
        .find_map(|dir| python_module(Path::new(dir), &module))
        .context("Python module not found in .venv, VIRTUAL_ENV or Python site directories")
}

fn executable(root: &Path, name: &str) -> Result<PathBuf> {
    use std::io::Read;
    let paths = std::env::var_os("PATH").context("PATH is unset")?;
    for dir in std::env::split_paths(&paths) {
        let file = root.join(dir).join(name);
        if !file.is_file() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if file.metadata()?.permissions().mode() & 0o111 == 0 {
                continue;
            }
        }
        let mut bytes = [0; 512];
        let n = std::fs::File::open(&file)?.read(&mut bytes)?;
        ensure!(
            !bytes[..n].contains(&0),
            "{} is a binary, not a text script",
            file.display()
        );
        return Ok(file);
    }
    bail!("no executable {name} on PATH")
}

fn with_tail(mut path: PathBuf, rest: &str) -> PathBuf {
    if !rest.is_empty() {
        path.push(rest);
    }
    path
}

/// Show the package layout first. Changelogs and other Markdown files can
/// otherwise consume the whole budget before the first source declaration.
pub(super) fn outline(dir: &Path, alias: &str) -> Result<String> {
    let mut out = format!("[dependency {alias} = {}]\n", dir.display());
    let mut dirs = vec![dir.to_owned()];
    if dir.join("src").is_dir() {
        dirs.push(dir.join("src"));
    }
    let mut files = Vec::new();
    for base in dirs {
        let mut entries = Vec::new();
        for e in std::fs::read_dir(&base)? {
            let e = e?;
            let file = e.path();
            let rel = file.strip_prefix(dir)?.to_string_lossy().replace('\\', "/");
            if e.file_type()?.is_dir() && !rel.starts_with('.') && rel != "node_modules" {
                entries.push(format!("{rel}/"));
            } else if e.file_type()?.is_file()
                && !super::symbol::is_markdown(&rel)
                && crate::repomap::languages().for_path(&rel).is_some()
            {
                entries.push(rel.clone());
                files.push((rel, file));
            }
        }
        if !entries.is_empty() {
            entries.sort();
            out.push_str(&entries.join("  "));
            out.push('\n');
        }
    }
    files.sort_by_key(|(rel, _)| {
        (
            !matches!(
                rel.as_str(),
                "src/lib.rs"
                    | "lib.rs"
                    | "mod.rs"
                    | "__init__.py"
                    | "index.js"
                    | "index.ts"
                    | "index.d.ts"
            ),
            rel.clone(),
        )
    });
    let mut ctx = tree_sitter_tags::TagsContext::new();
    for (rel, file) in files {
        if let Some(config) = crate::repomap::languages().for_path(&rel)
            && let Ok(text) = std::fs::read_to_string(file)
        {
            let defs = crate::repomap::defs(&mut ctx, config, &text);
            if !defs.is_empty() {
                out.push_str(&format!(
                    "\n{alias}/{rel}\n{}",
                    super::symbol::outline(&defs)
                ));
            }
        }
    }
    if out.lines().count() == 1 {
        out.push_str("No top-level source files. Use list_dir or read_symbol.");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        adapters::lsp::tests::Workspace, domain::message::Access, skills::Skills,
        tools::ToolRegistry,
    };
    use serde_json::json;
    use std::sync::Arc;

    fn tools(w: &Workspace) -> ToolRegistry {
        ToolRegistry::new(w.0.clone(), Arc::new(Skills::default()))
    }

    #[tokio::test]
    async fn paths_require_approval_and_cannot_be_edited_or_escape() {
        let w = Workspace::new();
        let tools = tools(&w);
        for path in ["cargo:lib", "go:a/b", "npm:@a/b", "py:a", "bin:a"] {
            let args = json!({"path":path, "content":"oops"}).to_string();
            for tool in ["read", "outline", "read_symbol", "list_dir", "grep"] {
                for access in [Access::ReadOnly, Access::Plan, Access::Full] {
                    assert!(tools.needs_approval(access, tool, &args));
                }
            }
            assert!(
                tools
                    .run(Access::Full, None, "write_file", &args)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("reading and searching only")
            );
        }
        for path in [
            "py:..",
            "go:/etc",
            "cargo:lib/../file",
            "npm:",
            "bin:a/b",
            "npm:foo\\..\\bar",
        ] {
            assert!(Cache::default().resolve(&w.0, path).await.is_err());
        }
    }

    #[test]
    fn metadata_respects_versions_and_nested_module_replacements() {
        let data = json!({"packages":[
            {"name":"a-lib","version":"1.0.0","manifest_path":"/one/Cargo.toml"},
            {"name":"a-lib","version":"2.0.0","manifest_path":"/two/Cargo.toml"}
        ]});
        assert!(cargo_package(&data, "a-lib").is_err());
        assert_eq!(
            cargo_package(&data, "a_lib@2.0.0").unwrap(),
            Path::new("/two")
        );
        let modules = br#"{"Path":"a/b/sub","Replace":{"Dir":"/local"}}
        {"Path":"a/b","Dir":"/main"}"#;
        assert_eq!(
            go_package(modules, "a/b/sub/lib.go").unwrap(),
            Path::new("/local/lib.go")
        );
        assert_eq!(
            go_package(modules, "a/b/subdir").unwrap(),
            Path::new("/main/subdir")
        );
        assert!(go_package(modules, "a/bc").is_err());
    }

    #[tokio::test]
    async fn virtual_paths_work_through_the_read_only_registry() {
        let w = Workspace::new();
        let tools = tools(&w);
        for (file, body) in [
            (
                "node_modules/@example/lib/index.ts",
                "export function fetchData() { return 42; }",
            ),
            (
                "node_modules/plain/index.js",
                "function fetchData() { return 42; }",
            ),
            (
                ".venv/lib/python3.12/site-packages/demo/code.py",
                "def fetchData():\n    return 42",
            ),
        ] {
            std::fs::create_dir_all(w.0.join(file).parent().unwrap()).unwrap();
            w.file(file, body);
        }
        for (tool, args, expected) in [
            (
                "read_symbol",
                json!({"path":"npm:@example/lib","symbol":"fetchData"}),
                "return 42",
            ),
            (
                "read_symbol",
                json!({"path":"py:demo.code","symbol":"fetchData"}),
                "return 42",
            ),
            ("outline", json!({"path":"npm:plain"}), "fetchData"),
            (
                "grep",
                json!({"path":"py:demo","pattern":"return"}),
                "return 42",
            ),
            ("list_dir", json!({"path":"npm:@example/lib"}), "index.ts"),
            (
                "read",
                json!({"path":"npm:@example/lib/index.ts"}),
                "return 42",
            ),
        ] {
            let out = tools
                .run(Access::ReadOnly, None, tool, &args.to_string())
                .await
                .unwrap();
            assert!(out.contains(expected), "{tool}: {out}");
        }
        let file = w.file("script", "#!/usr/bin/env bash\nfetchData() { echo 42; }\n");
        let out = tools
            .run(
                Access::ReadOnly,
                None,
                "read_symbol",
                &json!({"path":file,"symbol":"fetchData"}).to_string(),
            )
            .await
            .unwrap();
        assert!(out.contains("echo 42"));
    }

    #[tokio::test]
    #[ignore = "requires the local Cargo source cache"]
    async fn cached_crate_navigation() {
        let tools = ToolRegistry::new(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")),
            Arc::new(Skills::default()),
        );
        let out = tools
            .run(
                Access::ReadOnly,
                None,
                "outline",
                r#"{"path":"cargo:tokio"}"#,
            )
            .await
            .unwrap();
        assert!(out.contains("src/sync/") && !out.contains("CHANGELOG.md"));
        let out = tools
            .run(
                Access::ReadOnly,
                None,
                "read_symbol",
                r#"{"path":"cargo:tokio/src/sync","symbol":"Mutex::lock"}"#,
            )
            .await
            .unwrap();
        assert!(
            out.contains("pub async fn lock(") && !out.contains("[ambiguous"),
            "{out}"
        );
    }

    #[tokio::test]
    #[ignore = "requires Cargo, Go, python3 and a POSIX shell on PATH"]
    async fn offline_toolchains() {
        let w = Workspace::new();
        let cache = Cache::default();
        w.file(
            "Cargo.toml",
            "[package]\nname='fixture'\nversion='1.0.0'\nedition='2021'\n[lib]\npath='lib.rs'\n",
        );
        w.file(
            "Cargo.lock",
            "version = 3\n[[package]]\nname = \"fixture\"\nversion = \"1.0.0\"\n",
        );
        w.file("lib.rs", "pub fn stat() {}");
        w.file("go.mod", "module example.org/app\n\ngo 1.20\nrequire example.org/pkg v1.0.0\nreplace example.org/pkg => ./pkg\n");
        std::fs::create_dir(w.0.join("pkg")).unwrap();
        w.file("pkg/go.mod", "module example.org/pkg\n\ngo 1.20\n");
        w.file("pkg/lib.go", "package pkg\nfunc Stat() {}");
        assert_eq!(
            cache.resolve(&w.0, "cargo:fixture/lib.rs").await.unwrap(),
            w.0.join("lib.rs")
        );
        assert_eq!(
            cache
                .resolve(&w.0, "go:example.org/pkg/lib.go")
                .await
                .unwrap(),
            w.0.join("pkg/lib.go")
        );
        std::fs::create_dir(w.0.join("other")).unwrap();
        w.file("other/go.mod", "module example.org/pkg\n\ngo 1.20\n");
        w.file("other/lib.go", "package pkg\nfunc Other() {}");
        let original = std::fs::read_to_string(w.0.join("go.mod")).unwrap();
        w.file("go.mod", &original.replace("./pkg", "./other"));
        assert_eq!(
            cache
                .resolve(&w.0, "go:example.org/pkg/lib.go")
                .await
                .unwrap(),
            w.0.join("other/lib.go")
        );
        assert!(cache.resolve(&w.0, "py:json").await.unwrap().is_dir());
        assert!(
            cache
                .resolve(&w.0, "bin:sh")
                .await
                .unwrap_err()
                .to_string()
                .contains("binary")
        );
    }
}
