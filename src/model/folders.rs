//! Which folder a model's files are in.
//!
//! The engine loads the largest weights file of a model's folder, so a folder
//! must hold one quantization. Pulls before 0.3.1 put every quantization of a
//! GGUF repo into the folder named after the repo; [`mixed`] finds what is
//! wrong with those and [`separate`] puts it right.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::index::{ModelEntry, ModelIndex, dir_size};
use super::resolver::{
    ModelFormat, ResolvedModel, catalog_entry_of_folder, folder_name, quantization_folder,
    quantization_of_file, requested_gguf_files, single_quantization,
};
use super::weights::{is_mmproj_sidecar, sort_as_loaded};

/// Where a pull puts a model, and what it has to fetch.
#[derive(Debug)]
pub struct PullTarget {
    /// The model, when it is installed already.
    pub installed: Option<ModelEntry>,
    /// The installed files are from another repo than a pull would use now.
    pub from_another_repo: bool,
    pub dir: PathBuf,
    /// Files of the pull that belong in `dir`; some may be there already.
    pub files: Vec<String>,
}

impl PullTarget {
    pub fn new(index: &ModelIndex, models_dir: &Path, resolved: &ResolvedModel) -> Self {
        // The same weights may be installed under another name of the repo.
        let has_the_weights = |entry: &&ModelEntry| {
            let mut weights = resolved.files.iter().filter(|file| is_weights(file));
            entry.hf_repo.as_ref() == Some(&resolved.hf_repo)
                && weights.all(|file| Path::new(&entry.path).join(file).exists())
        };
        let installed = index
            .get_exact(&resolved.id)
            .or_else(|| index.list().iter().find(has_the_weights))
            .cloned();

        let from_this_repo = |entry: &ModelEntry| match &entry.hf_repo {
            Some(repo) => *repo == resolved.hf_repo,
            None => {
                let folder = Path::new(&entry.path).file_name();
                folder == Some(OsStr::new(&resolved.dir_name))
                    || folder == Some(OsStr::new(&folder_name(&resolved.hf_repo)))
            }
        };
        let own_dir = installed
            .as_ref()
            .filter(|entry| from_this_repo(entry))
            .map(|entry| PathBuf::from(&entry.path))
            .filter(|dir| dir.is_dir());

        let mut files = resolved.files.clone();
        if let Some(dir) = &own_dir
            && resolved.format == ModelFormat::Gguf
        {
            // The repo may choose another file now than when the model was
            // pulled. Next to the installed one it would make a mixed folder.
            let present: Vec<_> = weights_in(dir)
                .iter()
                .map(|(file, _)| quantization_of_file(file))
                .collect();
            files.retain(|file| {
                is_mmproj_sidecar(file)
                    || present.is_empty()
                    || present.contains(&quantization_of_file(file))
            });
        }
        Self {
            from_another_repo: installed.as_ref().is_some_and(|e| !from_this_repo(e)),
            dir: own_dir.unwrap_or_else(|| models_dir.join(&resolved.dir_name)),
            installed,
            files,
        }
    }
}

fn is_weights(file: &str) -> bool {
    file.ends_with(".safetensors") || (file.ends_with(".gguf") && !is_mmproj_sidecar(file))
}

/// Weights of one quantization that need a folder of their own.
#[derive(Debug, PartialEq, Eq)]
pub struct Separation {
    /// Folder they are in, and the one they belong in, in the models directory.
    pub folder: String,
    pub target: String,
    /// Relative to `folder`. Empty when an interrupted run has moved them.
    pub files: Vec<String>,
    /// Installed models that use them. Empty for files that only the catalog
    /// knows; a scan lists those.
    pub models: Vec<String>,
}

impl std::fmt::Display for Separation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { folder, target, .. } = self;
        match self.models.join(", ") {
            models if models.is_empty() => write!(f, "{}", self.files.join(", "))?,
            models => write!(f, "{models}")?,
        }
        write!(f, ": moved from {folder} to {target}")
    }
}

/// What has to move so that every installed model has the folder it needs.
///
/// Files that neither an installed model nor the catalog names stay, and so
/// does a model whose files cannot be told by its name.
pub fn mixed(
    index: &ModelIndex,
    models_dir: &Path,
    catalogs_dir: Option<&Path>,
) -> Vec<Separation> {
    let on_disk = subfolders(models_dir);
    let of_models = index.list().iter().filter_map(|entry| {
        let path = Path::new(&entry.path);
        let folder = path.file_name()?.to_str()?;
        (path.parent() == Some(models_dir)).then(|| folder.to_string())
    });
    let folders: BTreeSet<String> = on_disk.iter().cloned().chain(of_models).collect();
    folders
        .iter()
        .flat_map(|folder| mixed_in(folder, &on_disk, index, models_dir, catalogs_dir))
        .collect()
}

fn mixed_in(
    folder: &str,
    on_disk: &[String],
    index: &ModelIndex,
    models_dir: &Path,
    catalogs_dir: Option<&Path>,
) -> Vec<Separation> {
    let dir = models_dir.join(folder);
    if dir.is_symlink() {
        return Vec::new();
    }
    let files = file_names(&dir);
    let quantizations: BTreeSet<_> = files.iter().map(|f| quantization_of_file(f)).collect();
    let is_mixed = quantizations.len() > 1;

    // Folders that an interrupted run has begun to fill.
    let begun: Vec<(String, Vec<String>)> = on_disk
        .iter()
        .filter(|other| other.starts_with(folder) && *other != folder)
        .filter_map(|other| {
            let files: Vec<String> = file_names(&models_dir.join(other));
            let quantization = single_quantization(&files)?;
            (quantization_folder(folder, &quantization) == *other).then_some((quantization, files))
        })
        .collect();
    if !is_mixed && begun.is_empty() {
        return Vec::new();
    }

    // Quantization → the models that use it.
    let mut wanted: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut staying: BTreeSet<Option<String>> = BTreeSet::new();
    let mut unnamed = false;
    for entry in index.list().iter().filter(|e| Path::new(&e.path) == dir) {
        if entry.id == folder && entry.hf_repo.is_none() {
            unnamed = true; // by a scan; see below
            continue;
        }
        let here = requested_gguf_files(&files, &entry.id);
        let moved = begun
            .iter()
            .find(|(_, files)| {
                here.is_empty() && !requested_gguf_files(files, &entry.id).is_empty()
            })
            .map(|(quantization, _)| quantization.clone());
        match single_quantization(&here).or(moved) {
            Some(quantization) => wanted
                .entry(quantization)
                .or_default()
                .push(entry.id.clone()),
            None if here.is_empty() => {
                staying.extend(files.first().map(|file| quantization_of_file(file)));
            }
            None => staying.extend(here.iter().map(|file| quantization_of_file(file))),
        }
    }

    if is_mixed {
        // Largest first: the shortcut goes to the file that ran under it.
        let mut named = BTreeSet::new();
        for file in &files {
            let Some(quantization) = quantization_of_file(file) else {
                continue;
            };
            if wanted.contains_key(&quantization) || staying.contains(&Some(quantization.clone())) {
                continue;
            }
            if let Some(entry) = catalog_entry_of_folder(folder, Some(file), catalogs_dir)
                && index.get_exact(&entry.shortcut).is_none()
                && named.insert(entry.shortcut)
            {
                wanted.insert(quantization, Vec::new());
            }
        }
        // A model that is named after the folder is the largest file. It goes
        // along with that file, but is no reason to move it.
        if unnamed && let Some(largest) = files.first().map(|file| quantization_of_file(file)) {
            match largest.as_ref().and_then(|q| wanted.get_mut(q)) {
                Some(models) => models.push(folder.to_string()),
                None => _ = staying.insert(largest),
            }
        }
    }

    wanted
        .into_iter()
        .filter(|(quantization, _)| !staying.contains(&Some(quantization.clone())))
        .filter_map(|(quantization, models)| {
            let of_it = |file: &&String| quantization_of_file(file).as_ref() == Some(&quantization);
            let here: Vec<String> = files.iter().filter(of_it).cloned().collect();
            let target = quantization_folder(folder, &quantization);
            let begun = begun.iter().find(|(q, _)| *q == quantization);
            // The same names in both folders are two pulls, not one half moved.
            let half_moved =
                begun.is_some_and(|(_, there)| here.iter().all(|f| !there.contains(f)));
            let already_apart = folder.ends_with(&quantization_folder("", &quantization));
            ((is_mixed && !already_apart) || half_moved).then(|| Separation {
                folder: folder.to_string(),
                target,
                files: here,
                models,
            })
        })
        .collect()
}

/// Move the weights of `separation` into their folder, copy the files that go
/// with them, and save the index. After an interruption, [`mixed`] finds what
/// is left to do.
pub fn separate(
    separation: &Separation,
    index: &mut ModelIndex,
    data_dir: &Path,
    models_dir: &Path,
) -> Result<()> {
    let from = models_dir.join(&separation.folder);
    let to = models_dir.join(&separation.target);
    let mut to_move = Vec::new();
    for file in &separation.files {
        match std::fs::metadata(to.join(file)) {
            Ok(there) if there.len() == std::fs::metadata(from.join(file))?.len() => {}
            Ok(_) => anyhow::bail!("{} already has a different {file}", to.display()),
            Err(_) => to_move.push(file),
        }
    }

    let mut moved = Vec::new();
    for file in to_move {
        let target = to.join(file);
        let result = std::fs::create_dir_all(target.parent().unwrap_or(&to))
            .and_then(|()| std::fs::rename(from.join(file), &target));
        if let Err(e) = result {
            for file in moved {
                std::fs::rename(to.join(file), from.join(file)).ok();
            }
            std::fs::remove_dir(&to).ok(); // only if it is empty
            return Err(e).with_context(|| format!("Could not move {file}"));
        }
        moved.push(file);
    }

    for name in companions_in(&from) {
        let (source, copy) = (from.join(&name), to.join(&name));
        if !same_size(&source, &copy) {
            std::fs::copy(&source, &copy)
                .with_context(|| format!("Could not copy {}", source.display()))?;
        }
    }

    let size_bytes = dir_size(&to);
    let used_by = |entry: &&mut ModelEntry| separation.models.contains(&entry.id);
    for entry in index.models.iter_mut().filter(used_by) {
        entry.path = to.to_string_lossy().into_owned();
        entry.size_bytes = size_bytes;
        if let Some(mmproj) = &mut entry.capabilities.mmproj_path
            && let Ok(name) = Path::new(mmproj.as_str()).strip_prefix(&from)
        {
            *mmproj = to.join(name).to_string_lossy().into_owned();
        }
    }
    index.save(data_dir, models_dir)
}

/// Delete the folders that [`separate`] has emptied: no weights are left, and
/// every file has a copy in a folder that it was separated into.
pub fn remove_emptied(index: &ModelIndex, models_dir: &Path) {
    let folders = subfolders(models_dir);
    for folder in &folders {
        let dir = models_dir.join(folder);
        let used = index.list().iter().any(|e| Path::new(&e.path) == dir);
        if used || !weights_in(&dir).is_empty() {
            continue;
        }
        let companions = companions_in(&dir);
        let copied = folders
            .iter()
            .filter(|other| other.starts_with(folder.as_str()) && *other != folder)
            .filter(|other| {
                single_quantization(&file_names(&models_dir.join(other)))
                    .is_some_and(|q| quantization_folder(folder, &q) == **other)
            })
            .any(|other| {
                let copy = |name: &PathBuf| models_dir.join(other).join(name);
                companions
                    .iter()
                    .all(|name| same_size(&dir.join(name), &copy(name)))
            });
        if copied {
            for name in &companions {
                std::fs::remove_file(dir.join(name)).ok();
            }
            remove_empty_dirs(&dir);
        }
    }
}

/// GGUF weights in a model folder with their sizes, first what the engine runs.
/// Hugging Face repos keep split files in subfolders, and so do the pulls.
fn weights_in(dir: &Path) -> Vec<(String, u64)> {
    let mut found = entries(dir, false);
    for (folder, path) in entries(dir, true) {
        let inside = entries(&path, false).into_iter();
        found.extend(inside.map(|(name, path)| (format!("{folder}/{name}"), path)));
    }
    let mut weights: Vec<(String, u64)> = found
        .into_iter()
        .filter(|(name, _)| name.ends_with(".gguf") && !is_mmproj_sidecar(name))
        .map(|(name, path)| (name, path.metadata().map(|m| m.len()).unwrap_or(0)))
        .collect();
    sort_as_loaded(&mut weights);
    weights
}

fn file_names(dir: &Path) -> Vec<String> {
    weights_in(dir).into_iter().map(|(file, _)| file).collect()
}

/// The files of a model folder that are not weights.
fn companions_in(dir: &Path) -> Vec<PathBuf> {
    entries(dir, false)
        .into_iter()
        .filter(|(name, _)| !name.ends_with(".gguf") || is_mmproj_sidecar(name))
        .filter(|(name, _)| !name.ends_with(super::downloader::PART_SUFFIX))
        .map(|(name, _)| PathBuf::from(name))
        .collect()
}

fn subfolders(dir: &Path) -> Vec<String> {
    entries(dir, true)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// Files or folders in `dir`, without links: moving one could break it, and
/// what it points to is not LMForge's.
fn entries(dir: &Path, folders: bool) -> Vec<(String, PathBuf)> {
    let mut found: Vec<(String, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let kind = entry.file_type();
            kind.is_ok_and(|kind| {
                if folders {
                    kind.is_dir()
                } else {
                    kind.is_file()
                }
            })
        })
        .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.path())))
        .collect();
    found.sort();
    found
}

fn same_size(a: &Path, b: &Path) -> bool {
    let size = |path: &Path| path.metadata().map(|m| m.len()).ok();
    size(a).is_some() && size(a) == size(b)
}

fn remove_empty_dirs(dir: &Path) {
    for (_, path) in entries(dir, true) {
        std::fs::remove_dir(path).ok(); // only if it is empty
    }
    std::fs::remove_dir(dir).ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::index::ModelCapabilities;

    const Q4: &str = "Qwen3-0.6B-UD-Q4_K_XL.gguf";
    const Q8: &str = "Qwen3-0.6B-UD-Q8_K_XL.gguf";
    const REPO: &str = "unsloth/Qwen3-0.6B-GGUF";
    const OLD: &str = "qwen3-0.6b-gguf";
    const Q4_FOLDER: &str = "qwen3-0.6b-gguf-ud-q4_k_xl";
    const Q8_FOLDER: &str = "qwen3-0.6b-gguf-ud-q8_k_xl";

    /// A models directory and its index.
    struct Models {
        dir: tempfile::TempDir,
        index: ModelIndex,
    }

    impl Models {
        fn new(files: &[&str], installed: &[(&str, Option<&str>, &str)]) -> Self {
            let mut models = Self {
                dir: tempfile::tempdir().unwrap(),
                index: ModelIndex::default(),
            };
            for file in files {
                models.write(file);
            }
            for (id, repo, folder) in installed {
                models.index.add(ModelEntry {
                    id: id.to_string(),
                    path: models.root().join(folder).to_string_lossy().into_owned(),
                    format: "gguf".to_string(),
                    engine: "llamacpp".to_string(),
                    hf_repo: repo.map(str::to_string),
                    size_bytes: 0,
                    capabilities: ModelCapabilities::default(),
                    added_at: String::new(),
                });
            }
            models
        }

        /// As v0.3.0 left it after pulling two quantizations.
        fn from_v030() -> Self {
            Self::new(
                &[&format!("{OLD}/{Q4}"), &format!("{OLD}/{Q8}")],
                &[
                    ("qwen3:0.6b:4bit", Some(REPO), OLD),
                    ("qwen3:0.6b:8bit", Some(REPO), OLD),
                ],
            )
        }

        fn root(&self) -> PathBuf {
            self.dir.path().join("models")
        }

        /// Files of 8-bit weights are larger than those of 4-bit ones.
        fn write(&self, file: &str) {
            let path = self.root().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let size = if file.contains("Q8") { 80 } else { 40 };
            std::fs::write(path, vec![0; size]).unwrap();
        }

        fn mixed(&self) -> Vec<Separation> {
            mixed(&self.index, &self.root(), None)
        }

        fn separate_all(&mut self) {
            let (data_dir, root) = (self.dir.path().to_path_buf(), self.root());
            for separation in self.mixed() {
                separate(&separation, &mut self.index, &data_dir, &root).unwrap();
            }
            remove_emptied(&self.index, &root);
        }

        fn folder_of(&self, id: &str) -> String {
            let path = Path::new(&self.index.get_exact(id).unwrap().path);
            path.strip_prefix(self.root())
                .unwrap()
                .to_string_lossy()
                .into_owned()
        }

        fn files(&self) -> Vec<String> {
            let mut all = Vec::new();
            let mut dirs = vec![self.root()];
            while let Some(dir) = dirs.pop() {
                for entry in std::fs::read_dir(dir).unwrap().flatten() {
                    if entry.path().is_dir() {
                        dirs.push(entry.path());
                    } else {
                        let path = entry.path().strip_prefix(self.root()).unwrap().to_owned();
                        all.push(path.to_string_lossy().replace('\\', "/"));
                    }
                }
            }
            all.sort();
            all
        }

        fn pull(&self, id: &str, file: &str) -> PullTarget {
            let quantization = quantization_of_file(file).unwrap();
            let resolved = ResolvedModel {
                id: id.to_string(),
                dir_name: quantization_folder(OLD, &quantization),
                hf_repo: REPO.to_string(),
                format: ModelFormat::Gguf,
                files: vec![file.to_string(), "mmproj-F16.gguf".to_string()],
                mtp: None,
            };
            PullTarget::new(&self.index, &self.root(), &resolved)
        }
    }

    #[test]
    fn a_first_pull_and_a_second_quantization_get_their_own_folders() {
        let models = Models::new(
            &[&format!("{OLD}/{Q4}")],
            &[("qwen3:0.6b:4bit", Some(REPO), OLD)],
        );
        let target = models.pull("qwen3:0.6b:8bit", Q8);
        assert!(target.installed.is_none());
        assert_eq!(target.dir, models.root().join(Q8_FOLDER));
        assert_eq!(target.files, [Q8, "mmproj-F16.gguf"]);
    }

    #[test]
    fn a_model_in_the_old_folder_stays_there() {
        for repo in [Some(REPO), None] {
            let models = Models::new(&[&format!("{OLD}/{Q4}")], &[("q:4bit", repo, OLD)]);
            let target = models.pull("q:4bit", Q4);
            assert!(target.installed.is_some() && !target.from_another_repo);
            assert_eq!(target.dir, models.root().join(OLD));
            assert_eq!(target.files, [Q4, "mmproj-F16.gguf"]);
            assert!(models.mixed().is_empty());
        }
    }

    #[test]
    fn an_installed_model_is_not_joined_by_a_file_that_the_repo_chooses_now() {
        let models = Models::new(
            &[&format!("{OLD}/Qwen3-0.6B-Q4_K_M.gguf")],
            &[("q:4bit", Some(REPO), OLD)],
        );
        let target = models.pull("q:4bit", Q4);
        assert_eq!(target.dir, models.root().join(OLD));
        assert_eq!(target.files, ["mmproj-F16.gguf"]);
    }

    #[test]
    fn an_installed_model_whose_folder_is_gone_is_pulled_again() {
        let models = Models::new(&[], &[("q:4bit", Some(REPO), OLD)]);
        let target = models.pull("q:4bit", Q4);
        assert_eq!(target.dir, models.root().join(Q4_FOLDER));
        assert_eq!(target.files, [Q4, "mmproj-F16.gguf"]);
    }

    #[test]
    fn a_model_from_another_repo_is_told_apart() {
        let models = Models::new(
            &[&format!("{OLD}/{Q4}")],
            &[("q:4bit", Some("other/Qwen3-0.6B-GGUF"), OLD)],
        );
        let target = models.pull("q:4bit", Q4);
        assert!(target.from_another_repo);
        assert_eq!(target.dir, models.root().join(Q4_FOLDER));
    }

    #[test]
    fn a_repo_id_is_installed_only_when_its_weights_are() {
        let models = Models::new(
            &[&format!("{Q8_FOLDER}/{Q8}")],
            &[("qwen3:0.6b:8bit", Some(REPO), Q8_FOLDER)],
        );
        assert!(models.pull(REPO, Q8).installed.is_some());
        assert!(
            models
                .pull(REPO, "Qwen3-0.6B-Q4_K_M.gguf")
                .installed
                .is_none()
        );
    }

    #[test]
    fn each_quantization_gets_its_own_folder_and_a_copy_of_the_projector() {
        let mut models = Models::from_v030();
        models.write(&format!("{OLD}/mmproj-F16.gguf"));
        for entry in &mut models.index.models {
            let mmproj = Path::new(&entry.path).join("mmproj-F16.gguf");
            entry.capabilities.mmproj_path = Some(mmproj.to_string_lossy().into_owned());
        }
        models.separate_all();

        let apart = [
            format!("{Q4_FOLDER}/{Q4}"),
            format!("{Q4_FOLDER}/mmproj-F16.gguf"),
            format!("{Q8_FOLDER}/{Q8}"),
            format!("{Q8_FOLDER}/mmproj-F16.gguf"),
        ];
        assert_eq!(models.files(), apart);
        assert!(!models.root().join(OLD).exists());
        let saved = ModelIndex::load(models.dir.path(), &models.root()).unwrap();
        for (id, folder, size) in [
            ("qwen3:0.6b:4bit", Q4_FOLDER, 80),
            ("qwen3:0.6b:8bit", Q8_FOLDER, 120),
        ] {
            assert_eq!(models.folder_of(id), folder);
            let entry = saved.get_exact(id).unwrap();
            assert_eq!(entry.size_bytes, size);
            let mmproj = PathBuf::from(entry.capabilities.mmproj_path.as_ref().unwrap());
            assert_eq!(mmproj, models.root().join(folder).join("mmproj-F16.gguf"));
        }
        assert!(models.mixed().is_empty(), "nothing left to do");
    }

    #[test]
    fn a_file_that_nothing_names_stays() {
        let mut models = Models::from_v030();
        models.write(&format!("{OLD}/Qwen3-0.6B-Q2_K.gguf"));
        models.separate_all();
        assert!(
            models
                .files()
                .contains(&format!("{OLD}/Qwen3-0.6B-Q2_K.gguf"))
        );
        assert_eq!(models.files().len(), 3);
        assert!(models.mixed().is_empty());
    }

    #[test]
    fn files_that_only_the_catalog_knows_are_separated_too() {
        // The 4-bit model was removed from the list, or the list was lost.
        for listed in [1, 0] {
            let mut models = Models::from_v030();
            models.index.remove("qwen3:0.6b:4bit");
            models.index.models.truncate(listed);
            models.separate_all();
            assert_eq!(
                models.files(),
                [format!("{Q4_FOLDER}/{Q4}"), format!("{Q8_FOLDER}/{Q8}")]
            );
        }
    }

    #[test]
    fn a_model_named_after_the_folder_goes_with_the_file_that_it_runs() {
        let mut models = Models::from_v030();
        models.index = Models::new(&[], &[(OLD, None, OLD)]).index;
        models.index.models[0].path = models.root().join(OLD).to_string_lossy().into_owned();
        models.separate_all();
        assert_eq!(models.folder_of(OLD), Q8_FOLDER);

        // A folder that the user has filled is left as it is.
        let models = Models::new(
            &["mine/a-Q4_K_M.gguf", "mine/a-Q8_0.gguf"],
            &[("mine", None, "mine")],
        );
        assert!(models.mixed().is_empty());
    }

    #[test]
    fn an_interrupted_separation_is_completed() {
        // Moved, but the index was not saved. The 8-bit file, if it is still
        // there, is alone in the old folder by now and may stay.
        let (q4, q8) = ((Q4, Q4_FOLDER), (Q8, Q8_FOLDER));
        for (moved, q8_folder) in [(&[q4][..], OLD), (&[q4, q8][..], Q8_FOLDER)] {
            let mut models = Models::from_v030();
            for (file, folder) in moved {
                std::fs::remove_file(models.root().join(OLD).join(file)).unwrap();
                models.write(&format!("{folder}/{file}"));
            }
            models.separate_all();
            assert_eq!(models.files().len(), 2);
            assert_eq!(models.folder_of("qwen3:0.6b:4bit"), Q4_FOLDER);
            assert_eq!(models.folder_of("qwen3:0.6b:8bit"), q8_folder);
            assert!(models.mixed().is_empty());
        }

        // The index was saved, but the old folder still has the projector.
        let mut models = Models::new(
            &[
                &format!("{OLD}/mmproj-F16.gguf"),
                &format!("{Q4_FOLDER}/{Q4}"),
                &format!("{Q4_FOLDER}/mmproj-F16.gguf"),
            ],
            &[("qwen3:0.6b:4bit", Some(REPO), Q4_FOLDER)],
        );
        models.separate_all();
        assert!(!models.root().join(OLD).exists());
    }

    #[test]
    fn half_moved_shards_are_completed() {
        let shard = |n: u8| format!("Big-Q4_K_M-0000{n}-of-00002.gguf");
        let mut models = Models::new(
            &[
                &format!("big-gguf-q4_k_m/{}", shard(1)),
                &format!("big-gguf/{}", shard(2)),
            ],
            &[("big:4bit", Some("org/Big-GGUF"), "big-gguf")],
        );
        models.separate_all();
        assert_eq!(models.folder_of("big:4bit"), "big-gguf-q4_k_m");
        assert_eq!(models.files().len(), 2);
        assert!(!models.root().join("big-gguf").exists());
    }

    #[test]
    fn a_failed_move_changes_nothing() {
        let mut models = Models::from_v030();
        // A different file under the same name, from an interrupted pull.
        let partial = models.root().join(Q4_FOLDER).join(Q4);
        std::fs::create_dir_all(partial.parent().unwrap()).unwrap();
        std::fs::write(&partial, "part").unwrap();
        let before = models.files();

        let separation = models.mixed().remove(0);
        assert_eq!(separation.models, ["qwen3:0.6b:4bit"]);
        let (data_dir, root) = (models.dir.path().to_path_buf(), models.root());
        let error = separate(&separation, &mut models.index, &data_dir, &root).unwrap_err();
        assert!(
            error.to_string().contains("already has a different"),
            "{error}"
        );
        assert_eq!(models.files(), before);
        assert_eq!(models.folder_of("qwen3:0.6b:4bit"), OLD);
    }

    #[test]
    fn f16_and_bf16_of_an_earlier_pull_are_separated() {
        // Up to v0.3.2 `f16` also downloaded `BF16`, and either could run.
        let mut models = Models::new(
            &["nomic-gguf/nomic.F16.gguf", "nomic-gguf/nomic.BF16.gguf"],
            &[("nomic:f16", Some("org/Nomic-GGUF"), "nomic-gguf")],
        );
        models.separate_all();
        assert_eq!(models.folder_of("nomic:f16"), "nomic-gguf-f16");
        assert_eq!(
            models.files(),
            [
                "nomic-gguf-f16/nomic.F16.gguf",
                "nomic-gguf/nomic.BF16.gguf"
            ]
        );
    }
}
