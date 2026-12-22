//! Shared libraries an engine needs but the host cannot provide.
//!
//! Upstream's portable llama.cpp builds (and CUDA bundles published before the
//! allowlist gate in `scripts/llamacpp-cuda/check-bundle-deps.sh`) depend on
//! host libraries such as `libgomp.so.1` or `libvulkan.so.1` that minimal
//! server images omit. Without a check, the only symptom is exit 127 on the
//! first chat. This module finds those gaps at install time and in
//! `lmforge doctor` (by running `ldd`), and turns the dynamic loader's error
//! line into a typed load error with a distro-specific fix (ADR-004).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Per-object `ldd` budget. `ldd` maps the object without running it; a
/// healthy call takes milliseconds, so this only bounds a wedged loader.
const LDD_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest stderr excerpt carried in an error message.
const MAX_EXCERPT_CHARS: usize = 300;

/// One library the dynamic loader cannot find, and which objects need it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingLibrary {
    pub library: String,
    pub needed_by: Vec<PathBuf>,
}

/// Library names `ldd` reports as `<lib> => not found`, each once (glibc's
/// `ldd` repeats the line for every object in the tree that needs it).
pub fn parse_ldd_not_found(output: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in output.lines() {
        let Some((name, target)) = line.split_once("=>") else {
            continue;
        };
        let name = name.trim();
        if target.trim() == "not found" && !name.is_empty() && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// The library named in a dynamic-loader failure such as
/// `llama-server: error while loading shared libraries: libgomp.so.1: cannot
/// open shared object file: No such file or directory`.
pub fn loader_missing_library(stderr: &str) -> Option<String> {
    const MARKER: &str = "error while loading shared libraries:";
    stderr.lines().find_map(|line| {
        let rest = line.split_once(MARKER)?.1.trim_start();
        let lib = rest.split(':').next()?.trim();
        (!lib.is_empty()).then(|| lib.to_string())
    })
}

/// The last non-blank stderr line, capped at [`MAX_EXCERPT_CHARS`]. The last
/// line is where llama.cpp and the loader print the fatal cause; earlier lines
/// are start-up banners.
pub fn last_meaningful_line(stderr: &str) -> Option<String> {
    let line = stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    if line.chars().count() <= MAX_EXCERPT_CHARS {
        return Some(line.to_string());
    }
    let mut capped: String = line.chars().take(MAX_EXCERPT_CHARS).collect();
    capped.push('…');
    Some(capped)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DistroFamily {
    Debian,
    Rhel,
    Arch,
    Suse,
}

/// Distro family from `/etc/os-release` content (`ID` and `ID_LIKE`).
fn distro_family(os_release: &str) -> Option<DistroFamily> {
    let ids: Vec<String> = os_release
        .lines()
        .filter_map(|l| l.strip_prefix("ID=").or_else(|| l.strip_prefix("ID_LIKE=")))
        .flat_map(|v| {
            v.trim_matches('"')
                .split_whitespace()
                .map(str::to_ascii_lowercase)
                .collect::<Vec<_>>()
        })
        .collect();
    let has = |names: &[&str]| ids.iter().any(|id| names.contains(&id.as_str()));
    if has(&["debian", "ubuntu"]) {
        Some(DistroFamily::Debian)
    } else if has(&["rhel", "fedora", "centos", "rocky", "almalinux"]) {
        Some(DistroFamily::Rhel)
    } else if has(&["arch"]) {
        Some(DistroFamily::Arch)
    } else if has(&["suse", "opensuse"]) {
        Some(DistroFamily::Suse)
    } else {
        None
    }
}

/// Package providing `library`, per family: (Debian, RHEL, Arch, SUSE).
fn package_for(library: &str) -> Option<[&'static str; 4]> {
    match library {
        "libgomp.so.1" => Some(["libgomp1", "libgomp", "gcc-libs", "libgomp1"]),
        "libvulkan.so.1" => Some([
            "libvulkan1",
            "vulkan-loader",
            "vulkan-icd-loader",
            "libvulkan1",
        ]),
        "libstdc++.so.6" => Some(["libstdc++6", "libstdc++", "gcc-libs", "libstdc++6"]),
        "libgcc_s.so.1" => Some(["libgcc-s1", "libgcc", "gcc-libs", "libgcc_s1"]),
        _ => None,
    }
}

/// How to install `library` on the host described by `os_release`.
pub fn install_hint(library: &str, os_release: Option<&str>) -> String {
    if library.starts_with("libcuda.so") {
        return "install the NVIDIA driver (it provides libcuda.so.1)".to_string();
    }
    let family = os_release.and_then(distro_family);
    match (family, package_for(library)) {
        (Some(DistroFamily::Debian), Some(p)) => format!("sudo apt install {}", p[0]),
        (Some(DistroFamily::Rhel), Some(p)) => format!("sudo dnf install {}", p[1]),
        (Some(DistroFamily::Arch), Some(p)) => format!("sudo pacman -S {}", p[2]),
        (Some(DistroFamily::Suse), Some(p)) => format!("sudo zypper install {}", p[3]),
        _ => format!("install the package that provides {library}"),
    }
}

/// `/etc/os-release` of this host, when readable.
pub fn host_os_release() -> Option<String> {
    std::fs::read_to_string("/etc/os-release").ok()
}

/// Objects worth checking in an engine directory: `llama-*` executables and
/// every `*.so*` in the directory itself (flat upstream layout) and in `lib/`
/// (bundled-variant layout).
fn engine_objects(dir: &Path) -> Vec<PathBuf> {
    let mut objects = Vec::new();
    for d in [dir.to_path_buf(), dir.join("lib")] {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_exe = d == dir && name.starts_with("llama-") && !name.contains('.');
            if is_exe || name.contains(".so") {
                objects.push(path);
            }
        }
    }
    objects.sort();
    objects
}

/// Libraries the loader cannot resolve for the engine installed in `dir`.
///
/// Linux only: other platforms return an empty list. `Err` means `ldd` itself
/// could not run, so the check is inconclusive (not that libraries are
/// missing).
pub async fn missing_shared_libs(dir: &Path) -> anyhow::Result<Vec<MissingLibrary>> {
    if !cfg!(target_os = "linux") {
        return Ok(Vec::new());
    }
    let mut by_library: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for object in engine_objects(dir) {
        for library in ldd_not_found(&object).await? {
            by_library.entry(library).or_default().push(object.clone());
        }
    }
    Ok(by_library
        .into_iter()
        .map(|(library, needed_by)| MissingLibrary { library, needed_by })
        .collect())
}

/// Run `ldd` on one object, mirroring the engine's spawn environment: the
/// bundled `lib/` sits on `LD_LIBRARY_PATH` (see the llama.cpp adapter).
async fn ldd_not_found(object: &Path) -> anyhow::Result<Vec<String>> {
    let mut cmd = tokio::process::Command::new("ldd");
    cmd.arg(object)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Some(bundled) = object
        .parent()
        .map(|p| p.join("lib"))
        .filter(|p| p.is_dir())
    {
        cmd.env("LD_LIBRARY_PATH", bundled);
    }
    let output = tokio::time::timeout(LDD_TIMEOUT, cmd.output())
        .await
        .map_err(|_| anyhow::anyhow!("ldd timed out on {}", object.display()))?
        .map_err(|e| anyhow::anyhow!("cannot run ldd: {e}"))?;
    // ldd exits non-zero for non-dynamic files ("not a dynamic executable");
    // only its `not found` lines matter.
    Ok(parse_ldd_not_found(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// Most object names listed per missing library. `ldd` reports transitive
/// misses, so one absent library implicates nearly every file in the engine;
/// the names only show where it bites, the fix is the same.
const MAX_NAMED_USERS: usize = 3;

/// One line per missing library with its install hint, for the installer
/// warning and `lmforge doctor`. `llama-server` is named first when affected:
/// it is the binary LMForge runs.
pub fn describe(missing: &[MissingLibrary], os_release: Option<&str>) -> Vec<String> {
    missing
        .iter()
        .map(|m| {
            let mut users: Vec<String> = m
                .needed_by
                .iter()
                .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .collect();
            users.sort_by_key(|n| (n != "llama-server", n.clone()));
            users.dedup();
            let mut named = users
                .iter()
                .take(MAX_NAMED_USERS)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            if users.len() > MAX_NAMED_USERS {
                named.push_str(&format!(" and {} more", users.len() - MAX_NAMED_USERS));
            }
            format!(
                "{} (needed by {named}) — fix: {}",
                m.library,
                install_hint(&m.library, os_release)
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const UBUNTU: &str = "PRETTY_NAME=\"Ubuntu 26.04 LTS\"\nID=ubuntu\nID_LIKE=debian\n";
    const ROCKY: &str = "NAME=\"Rocky Linux\"\nID=\"rocky\"\nID_LIKE=\"rhel centos fedora\"\n";
    const ARCH: &str = "NAME=\"Arch Linux\"\nID=arch\n";
    const SUSE: &str = "ID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\"\n";
    const ALPINE: &str = "ID=alpine\n";

    const LDD_OUTPUT: &str = "\
\tlinux-vdso.so.1 (0x00007ffd4b5f2000)
\tlibggml-base.so.0 => /opt/lmforge/lib/libggml-base.so.0 (0x00007f0b1c000000)
\tlibgomp.so.1 => not found
\tlibcuda.so.1 => not found
\tlibstdc++.so.6 => /lib/x86_64-linux-gnu/libstdc++.so.6 (0x00007f0b1bc00000)
\t/lib64/ld-linux-x86-64.so.2 (0x00007f0b1c400000)
";

    #[test]
    fn ldd_parser_returns_only_unresolved_libraries() {
        assert_eq!(
            parse_ldd_not_found(LDD_OUTPUT),
            vec!["libgomp.so.1".to_string(), "libcuda.so.1".to_string()]
        );
    }

    #[test]
    fn ldd_parser_reports_a_repeated_miss_once() {
        let output = "\tlibgomp.so.1 => not found\n\tlibggml.so.0 => /x/libggml.so.0 (0x1)\n\tlibgomp.so.1 => not found\n";
        assert_eq!(
            parse_ldd_not_found(output),
            vec!["libgomp.so.1".to_string()]
        );
    }

    #[test]
    fn describe_caps_the_named_objects_and_puts_llama_server_first() {
        let needed_by = [
            "libggml.so",
            "libllama.so",
            "llama-cli",
            "llama-server",
            "libmtmd.so",
        ]
        .iter()
        .map(|n| PathBuf::from("/x").join(n))
        .collect();
        let missing = vec![MissingLibrary {
            library: "libgomp.so.1".into(),
            needed_by,
        }];
        assert_eq!(
            describe(&missing, Some(UBUNTU)),
            vec![
                "libgomp.so.1 (needed by llama-server, libggml.so, libllama.so and 2 more) — fix: sudo apt install libgomp1"
                    .to_string()
            ]
        );
    }

    #[test]
    fn ldd_parser_returns_nothing_for_static_or_fully_resolved_objects() {
        assert!(parse_ldd_not_found("\tstatically linked\n").is_empty());
        assert!(parse_ldd_not_found("\tnot a dynamic executable\n").is_empty());
        assert!(parse_ldd_not_found("\tlinux-vdso.so.1 (0x00007ffd4b5f2000)\n").is_empty());
        assert!(parse_ldd_not_found("").is_empty());
    }

    #[test]
    fn loader_error_names_the_missing_library() {
        let stderr = "/home/u/.lmforge/engines/llama-server: error while loading shared \
                      libraries: libgomp.so.1: cannot open shared object file: No such file \
                      or directory\n";
        assert_eq!(
            loader_missing_library(stderr).as_deref(),
            Some("libgomp.so.1")
        );
    }

    #[test]
    fn loader_error_absent_from_ordinary_engine_output() {
        let stderr = "main: loading model\nerror: failed to allocate CUDA buffer\n";
        assert_eq!(loader_missing_library(stderr), None);
        assert_eq!(loader_missing_library(""), None);
    }

    #[test]
    fn last_meaningful_line_skips_trailing_blank_lines() {
        let stderr = "banner\nerror: model file is truncated\n\n   \n";
        assert_eq!(
            last_meaningful_line(stderr).as_deref(),
            Some("error: model file is truncated")
        );
        assert_eq!(last_meaningful_line("\n \n"), None);
    }

    #[test]
    fn last_meaningful_line_is_capped() {
        let long = "x".repeat(MAX_EXCERPT_CHARS + 50);
        let line = last_meaningful_line(&long).unwrap();
        assert_eq!(line.chars().count(), MAX_EXCERPT_CHARS + 1);
        assert!(line.ends_with('…'));
    }

    #[test]
    fn install_hint_uses_the_host_package_manager() {
        assert_eq!(
            install_hint("libgomp.so.1", Some(UBUNTU)),
            "sudo apt install libgomp1"
        );
        assert_eq!(
            install_hint("libgomp.so.1", Some(ROCKY)),
            "sudo dnf install libgomp"
        );
        assert_eq!(
            install_hint("libvulkan.so.1", Some(ARCH)),
            "sudo pacman -S vulkan-icd-loader"
        );
        assert_eq!(
            install_hint("libgomp.so.1", Some(SUSE)),
            "sudo zypper install libgomp1"
        );
    }

    #[test]
    fn install_hint_falls_back_to_a_generic_instruction() {
        assert_eq!(
            install_hint("libgomp.so.1", Some(ALPINE)),
            "install the package that provides libgomp.so.1"
        );
        assert_eq!(
            install_hint("libfoo.so.3", Some(UBUNTU)),
            "install the package that provides libfoo.so.3"
        );
        assert_eq!(
            install_hint("libgomp.so.1", None),
            "install the package that provides libgomp.so.1"
        );
    }

    #[test]
    fn install_hint_points_libcuda_at_the_driver() {
        assert_eq!(
            install_hint("libcuda.so.1", Some(UBUNTU)),
            "install the NVIDIA driver (it provides libcuda.so.1)"
        );
    }

    #[test]
    fn describe_names_the_objects_that_need_each_library() {
        let missing = vec![MissingLibrary {
            library: "libgomp.so.1".into(),
            needed_by: vec![
                PathBuf::from("/x/lib/libggml-base.so"),
                PathBuf::from("/x/lib/libggml-cpu.so"),
            ],
        }];
        assert_eq!(
            describe(&missing, Some(UBUNTU)),
            vec![
                "libgomp.so.1 (needed by libggml-base.so, libggml-cpu.so) — fix: sudo apt install libgomp1"
                    .to_string()
            ]
        );
    }

    #[test]
    fn engine_objects_covers_executables_and_both_library_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("lib")).unwrap();
        for f in [
            "llama-server",
            "llama-cli",
            "libggml.so",
            "VERSION",
            "LICENSE.txt",
            "lib/libgomp.so.1",
            "lib/libcudart.so.12.8.90",
        ] {
            std::fs::write(root.join(f), b"").unwrap();
        }
        let names: Vec<String> = engine_objects(root)
            .iter()
            .map(|p| {
                p.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(
            names,
            vec![
                "lib/libcudart.so.12.8.90",
                "lib/libgomp.so.1",
                "libggml.so",
                "llama-cli",
                "llama-server"
            ]
        );
    }

    /// Builds a real executable whose `NEEDED` library is then deleted, so the
    /// scan sees exactly what a host without `libgomp1` looks like.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn scan_flags_a_library_the_loader_cannot_find() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src_lib = root.join("dep.c");
        let src_main = root.join("main.c");
        std::fs::write(&src_lib, "int lmforge_dep(void) { return 1; }\n").unwrap();
        std::fs::write(
            &src_main,
            "int lmforge_dep(void);\nint main(void) { return lmforge_dep(); }\n",
        )
        .unwrap();
        let lib = root.join("liblmforgemissing.so.1");
        let cc = |args: &[&std::ffi::OsStr]| {
            let status = std::process::Command::new("cc")
                .args(args)
                .status()
                .expect("a C compiler (`cc`) is required for this test");
            assert!(status.success(), "cc {args:?} failed");
        };
        cc(&[
            "-shared".as_ref(),
            "-fPIC".as_ref(),
            "-Wl,-soname,liblmforgemissing.so.1".as_ref(),
            "-o".as_ref(),
            lib.as_os_str(),
            src_lib.as_os_str(),
        ]);
        let exe = root.join("llama-server");
        cc(&[
            "-o".as_ref(),
            exe.as_os_str(),
            src_main.as_os_str(),
            lib.as_os_str(),
        ]);

        std::fs::remove_file(&lib).unwrap();
        let missing = missing_shared_libs(root).await.unwrap();
        assert_eq!(
            missing,
            vec![MissingLibrary {
                library: "liblmforgemissing.so.1".into(),
                needed_by: vec![exe.clone()],
            }]
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn scan_of_an_empty_directory_finds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(missing_shared_libs(dir.path()).await.unwrap().is_empty());
    }
}
