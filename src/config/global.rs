use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};

use super::{LmForgeConfig, schema};

/// Load global config from ~/.lmforge/config.toml
pub fn load(path: &Path) -> Result<LmForgeConfig> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read config file: {}", path.display()))?;

    let config: LmForgeConfig = toml::from_str(&content)
        .with_context(|| format!("Failed to parse config file: {}", path.display()))?;

    // Check schema version
    schema::check_version("config.toml", config.schema_version, 2)?;

    Ok(config)
}

/// Commented default `config.toml`. Settings are `#key = value` lines and prose
/// is `# text`; `edit::set` and the drift tests below rely on that.
const DEFAULT_CONFIG: &str = include_str!("default_config.toml");

/// Write the commented default config to `path` unless something is already
/// there; returns whether it was written.
///
/// `pins` are top-level string settings to activate, such as the data dir
/// chosen at install time. Everything else stays commented out, so it keeps
/// following the defaults of the running version.
pub fn write_default_if_absent(path: &Path, pins: &[(&str, &str)]) -> Result<bool> {
    let mut content = DEFAULT_CONFIG.to_string();
    for (key, value) in pins {
        let value = toml::Value::from(*value).to_string();
        content = super::edit::set(&content, (None, key), Some(&value))?;
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Cannot create config directory {}", parent.display()))?;
    }
    // `create_new` makes "absent" atomic: a concurrent init or a file the user
    // just created is never overwritten.
    let mut file = match owner_only().create_new(true).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("Failed to create config file: {}", path.display()));
        }
    };
    if let Err(e) = file.write_all(content.as_bytes()) {
        // A truncated file would be kept by the next init; leave none instead.
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(e).with_context(|| format!("Failed to write config file: {}", path.display()));
    }
    Ok(true)
}

/// Options for a file only its owner can read: the config may hold keys. On
/// Windows the user's profile folder already keeps other users out.
fn owner_only() -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

pub fn write_owner_only(path: &Path, content: &str) -> std::io::Result<()> {
    let mut file = owner_only().create(true).truncate(true).open(path)?;
    // The mode above does not apply to a file left behind by an earlier save.
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    file.write_all(content.as_bytes())
}

/// Write what differs between two configs into the file, or into the commented
/// default when there is none, and replace it atomically.
pub fn save(path: &Path, before: &LmForgeConfig, after: &LmForgeConfig) -> Result<()> {
    let current = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => DEFAULT_CONFIG.to_string(),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("Failed to read config file: {}", path.display()));
        }
    };
    let content = super::edit::apply(&current, before, after)?;

    // Atomic write: write to temp file then rename
    let temp_path = path.with_extension("toml.tmp");
    write_owner_only(&temp_path, &content)
        .with_context(|| format!("Failed to write temp config: {}", temp_path.display()))?;
    std::fs::rename(&temp_path, path)
        .with_context(|| format!("Failed to rename config file: {}", path.display()))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(config: &LmForgeConfig) -> serde_json::Value {
        serde_json::to_value(config).unwrap()
    }

    /// The template with every `#key = value` setting activated.
    fn uncommented_template() -> String {
        DEFAULT_CONFIG
            .lines()
            .map(|line| match line.strip_prefix('#') {
                Some(rest) if rest.starts_with(|c: char| c.is_ascii_lowercase()) => rest,
                _ => line,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn default_config_template_parses_to_the_built_in_defaults() {
        let config: LmForgeConfig = toml::from_str(DEFAULT_CONFIG).unwrap();
        assert_eq!(json(&config), json(&LmForgeConfig::default()));
    }

    /// Drift guard: a new, renamed or re-defaulted setting must be reflected in
    /// the template. Settings without a default only need to be mentioned.
    #[test]
    fn default_config_template_documents_every_setting_with_its_default() {
        fn compare(path: &str, defaults: &serde_json::Value, documented: &serde_json::Value) {
            let defaults = defaults.as_object().unwrap();
            let documented = documented.as_object().unwrap();
            for key in documented.keys() {
                assert!(defaults.contains_key(key), "unknown setting {path}{key}");
            }
            for (key, default) in defaults {
                let value = documented
                    .get(key)
                    .unwrap_or_else(|| panic!("{path}{key} is missing from the template"));
                match default {
                    serde_json::Value::Null => {}
                    serde_json::Value::Object(_) => compare(&format!("{key}."), default, value),
                    // f32 defaults print differently as f64: compare as f32.
                    serde_json::Value::Number(n) if n.is_f64() => assert_eq!(
                        n.as_f64().unwrap() as f32,
                        value.as_f64().unwrap() as f32,
                        "{path}{key}"
                    ),
                    _ => assert_eq!(default, value, "{path}{key}"),
                }
            }
        }

        let text = uncommented_template();
        let documented: serde_json::Value = toml::from_str(&text).unwrap();
        compare("", &json(&LmForgeConfig::default()), &documented);
        // Also typed, so the examples for settings without a default are valid.
        toml::from_str::<LmForgeConfig>(&text).unwrap();
    }

    #[test]
    fn writes_the_default_config_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new").join("config.toml");
        assert!(write_default_if_absent(&path, &[]).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_CONFIG);
        assert_eq!(json(&load(&path).unwrap()), json(&LmForgeConfig::default()));
    }

    #[cfg(unix)]
    #[test]
    fn config_file_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let created = dir.path().join("created.toml");
        write_default_if_absent(&created, &[]).unwrap();
        assert_eq!(mode(&created), 0o600);

        let saved = dir.path().join("saved.toml");
        for existing in [&saved, &saved.with_extension("toml.tmp")] {
            std::fs::write(existing, "port = 9000").unwrap();
            std::fs::set_permissions(existing, PermissionsExt::from_mode(0o644)).unwrap();
        }
        let before = LmForgeConfig::default();
        let mut after = before.clone();
        after.port = 9100;
        save(&saved, &before, &after).unwrap();
        assert_eq!(mode(&saved), 0o600);
        assert_eq!(load(&saved).unwrap().port, 9100);

        let missing = dir.path().join("missing.toml");
        save(&missing, &before, &after).unwrap();
        let written = std::fs::read_to_string(&missing).unwrap();
        assert!(written.contains("\nport = 9100\n"), "{written}");
        assert!(written.contains("\n#keep_alive = "), "{written}");
    }

    #[test]
    fn leaves_an_existing_config_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let existing = "# mine\r\nport=9000";
        std::fs::write(&path, existing).unwrap();
        assert!(!write_default_if_absent(&path, &[("data_dir", "/elsewhere")]).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), existing);
    }

    #[test]
    fn pinned_directories_are_the_only_active_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let windows_dir = r"D:\AI models\lmforge";
        let pins = [
            ("data_dir", windows_dir),
            ("models_dir", "/srv/it's \"shared\""),
        ];
        assert!(write_default_if_absent(&path, &pins).unwrap());

        let expected = LmForgeConfig {
            data_dir: Some(windows_dir.to_string()),
            models_dir: Some("/srv/it's \"shared\"".to_string()),
            ..Default::default()
        };
        assert_eq!(json(&load(&path).unwrap()), json(&expected));
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("#port = 11430")
        );
    }
}
