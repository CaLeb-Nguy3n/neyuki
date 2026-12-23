//! The runtime libraries of other targets, and `neyuki target`.
//!
//! `neyuki build --native` links with `libnyk_rt.a` for the target it builds
//! for. A release ships the host's next to `neyuki`; `neyuki target add`
//! downloads another target's from the same release into
//! `~/.neyuki/targets/v<version>/<triple>/`. The version is part of the path
//! because the library and the code the compiler emits share a private ABI:
//! an upgraded `neyuki` must not link with the library of the old one.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::target::validate_triple;
use crate::pkg::{paths::neyuki_home, registry::http_agent, sha256_hex, tarball};

const USAGE: &str = "\
Usage: neyuki target <command>

Commands:
  add <triple>...  Download the runtime library that `neyuki build --native
                   --target <triple>` links with, from this version's release
  list             List the installed and the available targets

NEYUKI_DOWNLOAD_URL overrides where releases are downloaded from.";

const RELEASES: &str = "https://github.com/neyuki-lang/neyuki/releases/download";

/// The most a runtime archive may be; they are about 10 MB.
const MAX_ARCHIVE: u64 = 64 * 1024 * 1024;

/// The file name of the runtime library for `triple`.
pub fn lib_name(triple: &str) -> &'static str {
    if triple.contains("windows-msvc") {
        "nyk_rt.lib"
    } else {
        "libnyk_rt.a"
    }
}

/// `triple` as releases spell it, which is Rust's way: clang calls the same
/// targets `x86_64-pc-linux-gnu`, `arm64-apple-darwin25.0.0` or
/// `x86_64-pc-windows-msvc19.33.0`. A target that releases do not cover
/// stays as it is.
pub fn release_triple(triple: &str) -> String {
    let mut parts = triple.split('-');
    let arch = match parts.next() {
        Some("x86_64" | "amd64") => "x86_64",
        Some("aarch64" | "arm64") => "aarch64",
        _ => return triple.to_string(),
    };
    let rest: Vec<&str> = parts.collect();
    let has = |name: &str| rest.contains(&name);
    let msvc = rest.iter().any(|part| part.starts_with("msvc"));
    // Some distributions' clang names no environment: `x86_64-suse-linux`.
    let system = if has("linux") && (has("gnu") || rest.last() == Some(&"linux")) {
        "unknown-linux-gnu"
    } else if has("linux") && has("musl") {
        "unknown-linux-musl"
    } else if (has("windows") && has("gnu")) || has("mingw32") {
        "pc-windows-gnu"
    } else if has("windows") && (msvc || rest.last() == Some(&"windows")) {
        "pc-windows-msvc"
    } else if rest
        .iter()
        .any(|part| part.starts_with("darwin") || part.starts_with("macos"))
    {
        "apple-darwin"
    } else {
        return triple.to_string();
    };
    format!("{}-{}", arch, system)
}

fn release_tag() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

/// Where this version's downloaded runtime libraries are.
fn targets_dir() -> Result<PathBuf, String> {
    Ok(neyuki_home()?.join("targets").join(release_tag()))
}

/// Where `neyuki target add` puts the library for `triple`.
pub fn installed_path(triple: &str) -> Option<PathBuf> {
    Some(library_in(&targets_dir().ok()?, &release_triple(triple)))
}

fn library_in(targets: &Path, triple: &str) -> PathBuf {
    targets.join(triple).join(lib_name(triple))
}

/// A release's files, by checksum.
struct Release {
    base: String,
    tag: String,
    agent: ureq::Agent,
    sums: String,
}

impl Release {
    fn open(base: &str, tag: &str) -> Result<Release, String> {
        let mut release = Release {
            base: base.trim_end_matches('/').to_string(),
            tag: tag.to_string(),
            agent: http_agent(Duration::from_secs(600)),
            sums: String::new(),
        };
        let sums = release.get("SHA256SUMS", 1024 * 1024)?;
        release.sums =
            String::from_utf8(sums).map_err(|_| "the release's SHA256SUMS is not text")?;
        Ok(release)
    }

    fn get(&self, file: &str, limit: u64) -> Result<Vec<u8>, String> {
        let url = format!("{}/{}/{}", self.base, self.tag, file);
        let failed = |why: String| format!("cannot download {}: {}", url, why);
        let mut response = self
            .agent
            .get(&url)
            .call()
            .map_err(|err| failed(err.to_string()))?;
        if !response.status().is_success() {
            return Err(failed(format!("the server answered {}", response.status())));
        }
        response
            .body_mut()
            .with_config()
            .limit(limit)
            .read_to_vec()
            .map_err(|err| failed(err.to_string()))
    }

    /// `(checksum, triple, file)` of each runtime archive.
    fn runtimes(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        let prefix = format!("nyk_rt-{}-", self.tag);
        self.sums.lines().filter_map(move |line| {
            let (sum, file) = line.split_once(char::is_whitespace)?;
            let file = file.trim_start().trim_start_matches('*').trim_end();
            let triple = file.strip_prefix(&prefix)?.strip_suffix(".tar.gz")?;
            Some((sum, triple, file))
        })
    }

    /// Downloads the library for `triple` to `dest`.
    fn install(&self, triple: &str, dest: &Path) -> Result<(), String> {
        let Some((expected, _, file)) = self.runtimes().find(|(_, t, _)| *t == triple) else {
            let available: Vec<&str> = self.runtimes().map(|(_, t, _)| t).collect();
            return Err(if available.is_empty() {
                format!("release {} has no runtime libraries", self.tag)
            } else {
                format!(
                    "release {} has no runtime library for '{}' (available: {})",
                    self.tag,
                    triple,
                    available.join(", ")
                )
            });
        };
        let archive = self.get(file, MAX_ARCHIVE)?;
        let actual = sha256_hex(&archive);
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(format!(
                "checksum mismatch for {}: expected {}, got {}; nothing was installed",
                file, expected, actual
            ));
        }
        let name = lib_name(triple);
        let (_, library) = tarball::unpack_to_memory(&archive)
            .map_err(|err| format!("{}: {}", file, err))?
            .into_iter()
            .find(|(path, _)| path == name)
            .ok_or_else(|| format!("{} has no {}", file, name))?;

        let dir = dest.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)
            .map_err(|err| format!("cannot create {}: {}", dir.display(), err))?;
        // Renamed into place, so a build never sees half a library.
        let partial = dir.join(format!("{}.{}", name, std::process::id()));
        std::fs::write(&partial, library)
            .and_then(|()| std::fs::rename(&partial, dest))
            .map_err(|err| {
                let _ = std::fs::remove_file(&partial);
                format!("cannot write {}: {}", dest.display(), err)
            })
    }
}

/// The targets with a library in `targets`, sorted.
fn installed_in(targets: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(targets)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|triple| library_in(targets, triple).is_file())
        .collect();
    names.sort();
    names
}

/// `neyuki target`.
pub fn run_cli(args: &[String]) -> Result<(), String> {
    let base = std::env::var("NEYUKI_DOWNLOAD_URL")
        .ok()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| RELEASES.to_string());
    let tag = release_tag();
    match args.first().map(String::as_str) {
        Some("add") if args.len() > 1 => {
            for triple in &args[1..] {
                validate_triple(triple)?;
            }
            let targets = targets_dir()?;
            let mut release = None;
            for triple in &args[1..] {
                let triple = release_triple(triple);
                let dest = library_in(&targets, &triple);
                if dest.is_file() {
                    println!("{} is already installed", triple);
                    continue;
                }
                if release.is_none() {
                    release = Some(Release::open(&base, &tag)?);
                }
                if let Some(release) = &release {
                    eprintln!("downloading the {} runtime for {}", tag, triple);
                    release.install(&triple, &dest)?;
                    println!("installed {}", dest.display());
                }
            }
            Ok(())
        }
        Some("list") if args.len() == 1 => {
            let installed = installed_in(&targets_dir()?);
            for triple in &installed {
                println!("{} (installed)", triple);
            }
            for (_, triple, _) in Release::open(&base, &tag)?.runtimes() {
                if !installed.iter().any(|name| name == triple) {
                    println!("{}", triple);
                }
            }
            Ok(())
        }
        Some("help" | "--help" | "-h") => {
            println!("{}", USAGE);
            Ok(())
        }
        _ => Err(USAGE.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_release_triple_normalizes_clang_spellings() {
        for (given, expected) in [
            ("x86_64-pc-linux-gnu", "x86_64-unknown-linux-gnu"),
            ("x86_64-linux-gnu", "x86_64-unknown-linux-gnu"),
            ("x86_64-suse-linux", "x86_64-unknown-linux-gnu"),
            ("x86_64-unknown-linux", "x86_64-unknown-linux-gnu"),
            ("aarch64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"),
            ("x86_64-alpine-linux-musl", "x86_64-unknown-linux-musl"),
            ("x86_64-w64-windows-gnu", "x86_64-pc-windows-gnu"),
            ("x86_64-w64-mingw32", "x86_64-pc-windows-gnu"),
            ("x86_64-pc-windows-msvc", "x86_64-pc-windows-msvc"),
            ("x86_64-pc-windows-msvc19.33.0", "x86_64-pc-windows-msvc"),
            ("arm64-apple-darwin25.0.0", "aarch64-apple-darwin"),
            ("x86_64-apple-macosx14.0", "x86_64-apple-darwin"),
            // Not ABI compatible with a released target, so left alone.
            ("aarch64-linux-android", "aarch64-linux-android"),
            ("x86_64-pc-windows-gnullvm", "x86_64-pc-windows-gnullvm"),
            ("riscv64-unknown-linux-gnu", "riscv64-unknown-linux-gnu"),
        ] {
            assert_eq!(release_triple(given), expected, "{}", given);
        }
    }

    /// Serves `files` (by URL path) on a free local port.
    fn serve(files: Vec<(String, Vec<u8>)>) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("bind");
        let port = server.server_addr().to_ip().expect("ip address").port();
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let found = files.iter().find(|(path, _)| path == request.url());
                let _ = match found {
                    Some((_, data)) => {
                        request.respond(tiny_http::Response::from_data(data.clone()))
                    }
                    None => request.respond(tiny_http::Response::empty(404)),
                };
            }
        });
        format!("http://127.0.0.1:{}", port)
    }

    #[test]
    fn test_install_checks_and_unpacks_the_release_archive() {
        let gnu = "x86_64-pc-windows-gnu";
        let msvc = "x86_64-pc-windows-msvc";
        let archive =
            tarball::pack(&[("libnyk_rt.a".to_string(), b"library".to_vec())]).expect("pack");
        let sums = format!(
            "{}  nyk_rt-v9.9.9-{}.tar.gz\n{} *nyk_rt-v9.9.9-{}.tar.gz\n{}  neyuki-v9.9.9-{}.zip\n",
            sha256_hex(&archive),
            gnu,
            "0".repeat(64),
            msvc,
            "1".repeat(64),
            msvc,
        );
        let base = serve(vec![
            ("/v9.9.9/SHA256SUMS".to_string(), sums.into_bytes()),
            (
                format!("/v9.9.9/nyk_rt-v9.9.9-{}.tar.gz", gnu),
                archive.clone(),
            ),
            (format!("/v9.9.9/nyk_rt-v9.9.9-{}.tar.gz", msvc), archive),
        ]);
        let targets = std::env::temp_dir().join(format!("neyuki-targets-{}", std::process::id()));

        let release = Release::open(&base, "v9.9.9").expect("open the release");
        let dest = library_in(&targets, gnu);
        release.install(gnu, &dest).expect("install");
        assert_eq!(std::fs::read(&dest).expect("library"), b"library");

        let bad = library_in(&targets, msvc);
        let err = release.install(msvc, &bad).unwrap_err();
        assert!(err.contains("checksum mismatch"), "{}", err);
        assert!(!bad.exists());
        assert_eq!(installed_in(&targets), [gnu]);

        let err = release.install("sparc-sun-solaris", &bad).unwrap_err();
        assert!(err.contains(&format!("available: {}, {}", gnu, msvc)));
        let err = Release::open(&base, "v0.0.1").err().expect("no release");
        assert!(err.contains("404"), "{}", err);
        let _ = std::fs::remove_dir_all(&targets);
    }
}
