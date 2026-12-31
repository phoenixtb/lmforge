//! Which file of a GGUF model folder the engine opens.
//!
//! One answer for the engine, the capability probes and the folder clean-up:
//! if they disagree, LMForge describes one model and runs another.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The weights of one model: a single file, or the parts of a split one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GgufWeights {
    /// In order. llama-server opens the first part and finds the others itself.
    files: Vec<PathBuf>,
    pub size_bytes: u64,
}

impl GgufWeights {
    /// The weights that the engine runs from `model_dir`, if it holds any.
    pub fn find(model_dir: &Path) -> Option<Self> {
        let mut found = gguf_files(model_dir, "");
        // Hugging Face repos keep split files in a subfolder, and so do the pulls.
        for (name, path) in children(model_dir) {
            if path.is_dir() {
                found.extend(gguf_files(&path, &format!("{name}/")));
            }
        }
        sort_as_loaded(&mut found);
        let model = model_of_part(&found.first()?.0).to_string();
        found.retain(|(name, _)| model_of_part(name) == model);
        Some(Self {
            size_bytes: found.iter().map(|(_, size)| size).sum(),
            files: found
                .into_iter()
                .map(|(name, _)| model_dir.join(name))
                .collect(),
        })
    }

    /// The file to give to the engine. It also holds the model's metadata.
    pub fn entry_file(&self) -> &Path {
        &self.files[0]
    }

    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }
}

/// Order files (relative to the model folder) by what the engine runs: the
/// folder's own files before those in subfolders, then the largest model, its
/// parts counted together and in order.
pub(crate) fn sort_as_loaded(files: &mut [(String, u64)]) {
    let mut totals: HashMap<String, u64> = HashMap::new();
    for (name, size) in files.iter() {
        *totals.entry(model_of_part(name).to_string()).or_default() += size;
    }
    files.sort_by_cached_key(|(name, _)| {
        let model = model_of_part(name);
        (name.contains('/'), Reverse(totals[model]), name.clone())
    });
}

/// Multimodal projector sidecar shipped alongside the weights.
pub(crate) fn is_mmproj_sidecar(file: &str) -> bool {
    file.rsplit('/')
        .next()
        .is_some_and(|name| name.starts_with("mmproj"))
}

/// `dir/m-00001-of-00003.gguf` → `dir/m`; other names stay as they are.
fn model_of_part(file: &str) -> &str {
    let number = |s: &str| s.len() == 5 && s.bytes().all(|b| b.is_ascii_digit());
    file.strip_suffix(".gguf")
        .and_then(|stem| stem.rsplit_once("-of-"))
        .filter(|(_, count)| number(count))
        .and_then(|(rest, _)| rest.rsplit_once('-'))
        .filter(|(_, part)| number(part))
        .map_or(file, |(model, _)| model)
}

fn gguf_files(dir: &Path, prefix: &str) -> Vec<(String, u64)> {
    children(dir)
        .into_iter()
        .filter(|(name, _)| name.ends_with(".gguf") && !is_mmproj_sidecar(name))
        .filter_map(|(name, path)| {
            let meta = path.metadata().ok().filter(|meta| meta.is_file())?;
            Some((format!("{prefix}{name}"), meta.len()))
        })
        .collect()
}

fn children(dir: &Path) -> Vec<(String, PathBuf)> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.path())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(files: &[(&str, usize)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, size) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, vec![0u8; *size]).unwrap();
        }
        dir
    }

    fn entry(files: &[(&str, usize)]) -> Option<(String, u64)> {
        let dir = folder(files);
        let weights = GgufWeights::find(dir.path())?;
        let name = weights.entry_file().strip_prefix(dir.path()).unwrap();
        let name = name.to_string_lossy().replace('\\', "/");
        Some((name, weights.size_bytes))
    }

    #[test]
    fn a_split_model_in_a_subfolder_starts_with_its_first_part() {
        let found = entry(&[
            ("Q8/m-Q8_0-00002-of-00003.gguf", 50),
            ("Q8/m-Q8_0-00001-of-00003.gguf", 10),
            ("Q8/m-Q8_0-00003-of-00003.gguf", 5),
        ]);
        assert_eq!(found, Some(("Q8/m-Q8_0-00001-of-00003.gguf".into(), 65)));
    }

    #[test]
    fn all_parts_are_listed_in_order() {
        let dir = folder(&[
            ("m-00002-of-00002.gguf", 9),
            ("m-00001-of-00002.gguf", 1),
            ("other.gguf", 3),
        ]);
        let weights = GgufWeights::find(dir.path()).unwrap();
        let names: Vec<_> = weights
            .files()
            .iter()
            .map(|f| f.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, ["m-00001-of-00002.gguf", "m-00002-of-00002.gguf"]);
    }

    #[test]
    fn a_split_model_is_compared_by_the_size_of_all_its_parts() {
        let found = entry(&[
            ("a-00001-of-00002.gguf", 6),
            ("a-00002-of-00002.gguf", 6),
            ("b.gguf", 10),
        ]);
        assert_eq!(found, Some(("a-00001-of-00002.gguf".into(), 12)));
    }

    #[test]
    fn the_folders_own_file_wins_over_a_larger_one_in_a_subfolder() {
        let found = entry(&[("m-Q4_K_M.gguf", 3), ("BF16/m-BF16.gguf", 30)]);
        assert_eq!(found, Some(("m-Q4_K_M.gguf".into(), 3)));
    }

    #[test]
    fn projectors_and_other_files_are_not_weights() {
        assert_eq!(entry(&[("mmproj-F16.gguf", 9), ("config.json", 2)]), None);
        assert!(GgufWeights::find(Path::new("/does/not/exist")).is_none());
    }

    #[test]
    fn only_a_part_number_is_cut_from_the_name() {
        for (file, model) in [
            ("m-00001-of-00003.gguf", "m"),
            ("m-1-of-3.gguf", "m-1-of-3.gguf"),
            ("best-of-both.gguf", "best-of-both.gguf"),
        ] {
            assert_eq!(model_of_part(file), model);
        }
    }
}
