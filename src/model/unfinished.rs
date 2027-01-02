//! Model folders whose download never ended.
//!
//! Since PR-32 an unfinished file is called `<name>.part`. Older versions left it
//! under the name of the complete one, so the files are asked as well: GGUF and
//! safetensors both say at the beginning how far they reach.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use super::downloader::PART_SUFFIX;

/// Why the model in `dir` cannot be complete. `None` when nothing speaks against it.
pub fn reason(dir: &Path) -> Option<String> {
    let files = files_in(dir);
    let name = |path: &Path| path.file_name().unwrap_or_default().display().to_string();
    if let Some(part) = files.iter().find(|f| name(f).ends_with(PART_SUFFIX)) {
        return Some(format!("{} is not complete", name(part)));
    }
    if let Some(cut) = files.iter().find(|f| is_cut_off(f)) {
        return Some(format!("{} ends too early", name(cut)));
    }
    let mut found: HashMap<(PathBuf, String, u32), u32> = HashMap::new();
    for file in &files {
        if let Some((model, count)) = split_of(&name(file)) {
            let folder = file.parent().unwrap_or(dir).to_path_buf();
            *found.entry((folder, model, count)).or_default() += 1;
        }
    }
    found
        .into_iter()
        .find(|((_, _, count), have)| have < count)
        .map(|((_, model, count), have)| format!("{have} of {count} files of {model} are there"))
}

/// Whether a weights file is shorter than its own header says.
pub fn is_cut_off(file: &Path) -> bool {
    match file.extension().and_then(|e| e.to_str()) {
        Some("gguf") => super::gguf_inspect::is_cut_off(file),
        Some("safetensors") => safetensors_end(file)
            .zip(file.metadata().ok())
            .is_some_and(|(end, metadata)| metadata.len() < end),
        _ => false,
    }
}

/// Where the last tensor of a safetensors file ends: 8 bytes with the length of
/// the header, the header in JSON, the data.
fn safetensors_end(file: &Path) -> Option<u64> {
    /// As in the reference implementation. More means that it is another format.
    const MAX_HEADER: u64 = 100_000_000;
    let mut reader = std::fs::File::open(file).ok()?;
    let mut length = [0; 8];
    reader.read_exact(&mut length).ok()?;
    let length = Some(u64::from_le_bytes(length)).filter(|length| *length <= MAX_HEADER)?;
    let mut header = Vec::new();
    reader.take(length).read_to_end(&mut header).ok()?;
    let data = 8 + length;
    if (header.len() as u64) < length {
        let is_json = header.first().is_none_or(|first| *first == b'{');
        return is_json.then_some(data);
    }
    let header: HashMap<String, serde_json::Value> = serde_json::from_slice(&header).ok()?;
    let ends = header
        .values()
        .filter_map(|tensor| tensor.get("data_offsets")?.get(1)?.as_u64());
    Some(data + ends.max().unwrap_or(0))
}

/// `m-00002-of-00003.gguf` → (`m`, 3).
fn split_of(name: &str) -> Option<(String, u32)> {
    let stem = name
        .strip_suffix(".gguf")
        .or_else(|| name.strip_suffix(".safetensors"))?;
    let number = |s: &str| s.parse().ok().filter(|_| s.len() == 5);
    let (rest, count) = stem.rsplit_once("-of-")?;
    let (model, part) = rest.rsplit_once('-')?;
    number(part)?;
    Some((model.to_string(), number(count)?))
}

/// The files of a model: in its folder and, for split ones, in a subfolder.
fn files_in(dir: &Path) -> Vec<PathBuf> {
    let list = |dir: &Path| -> Vec<PathBuf> {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        entries.map(|entry| entry.path()).collect()
    };
    let (folders, mut files): (Vec<_>, Vec<_>) = list(dir).into_iter().partition(|p| p.is_dir());
    files.extend(folders.iter().flat_map(|folder| list(folder)));
    files.retain(|path| path.is_file());
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn safetensors(data: usize) -> Vec<u8> {
        let header = br#"{"__metadata__":{"format":"pt"},"w":{"dtype":"U8","shape":[10],"data_offsets":[0,10]}}"#;
        let mut file = (header.len() as u64).to_le_bytes().to_vec();
        file.extend_from_slice(header);
        file.extend(vec![7; data]);
        file
    }

    /// Two tensors, the second one 32 bytes after the first.
    fn gguf(data: usize) -> Vec<u8> {
        let mut file = b"GGUF".to_vec();
        file.extend(3u32.to_le_bytes());
        file.extend(2u64.to_le_bytes());
        file.extend(0u64.to_le_bytes());
        for (name, offset) in [("a", 0u64), ("b", 32)] {
            file.extend((name.len() as u64).to_le_bytes());
            file.extend(name.as_bytes());
            file.extend(1u32.to_le_bytes());
            file.extend(4u64.to_le_bytes());
            file.extend(0u32.to_le_bytes());
            file.extend(offset.to_le_bytes());
        }
        file.extend(vec![7; data]);
        file
    }

    fn judge(files: &[(&str, Vec<u8>)]) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        reason(dir.path())
    }

    #[test]
    fn a_complete_model_is_not_called_unfinished() {
        assert_eq!(judge(&[("m.safetensors", safetensors(10))]), None);
        assert_eq!(
            judge(&[("m.gguf", gguf(64)), ("config.json", vec![])]),
            None
        );
        let parts = [
            ("Q8/m-00001-of-00002.gguf", gguf(64)),
            ("Q8/m-00002-of-00002.gguf", gguf(64)),
        ];
        assert_eq!(judge(&parts), None);
    }

    #[test]
    fn a_file_in_work_makes_its_model_unfinished() {
        let reason = judge(&[("config.json", vec![]), ("Q8/m.gguf.part", gguf(64))]);
        assert_eq!(reason.unwrap(), "m.gguf.part is not complete");
    }

    #[test]
    fn a_file_that_an_older_version_left_cut_off_is_recognised() {
        for data in [0, 9] {
            let reason = judge(&[("m.safetensors", safetensors(data))]).unwrap();
            assert_eq!(reason, "m.safetensors ends too early");
        }
        for (name, whole) in [("m.safetensors", safetensors(10)), ("m.gguf", gguf(64))] {
            let cut = whole[..40].to_vec(); // inside the header
            assert!(judge(&[(name, cut)]).is_some(), "{name}");
        }
        assert!(judge(&[("m.gguf", gguf(20))]).is_some());
    }

    #[test]
    fn a_split_model_needs_all_its_files() {
        let reason = judge(&[("m-00001-of-00003.safetensors", safetensors(10))]);
        assert_eq!(reason.unwrap(), "1 of 3 files of m are there");
    }

    #[test]
    fn files_in_another_format_are_not_judged() {
        for name in ["m.gguf", "m.safetensors", "m.bin"] {
            assert_eq!(judge(&[(name, b"not really weights".to_vec())]), None);
            assert_eq!(judge(&[(name, vec![])]), None);
        }
    }
}
