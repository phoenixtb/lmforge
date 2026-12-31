//! Changes single settings in the text of `config.toml`. Comments, the order of
//! the settings and everything else the user wrote stay as they are.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use toml_edit::{Document, DocumentMut, Item, TableLike, Value};

use super::LmForgeConfig;

/// The table a setting is in, `None` at the top of the file, and its name.
type Name<'a> = (Option<&'a str>, &'a str);

/// Write the settings in which `after` differs from `before` into `text`, and
/// take out those that LMForge no longer has. A setting that both have in common
/// is not touched: `text` may have a newer value, edited by hand.
pub fn apply(text: &str, before: &LmForgeConfig, after: &LmForgeConfig) -> Result<String> {
    let (before, after) = (settings(before)?, settings(after)?);
    let mut text = text.to_string();
    for name in super::REMOVED_SETTINGS.iter().map(|(name, _)| *name) {
        let name = name
            .split_once('.')
            .map_or((None, name), |(t, k)| (Some(t), k));
        text = set(&text, name, None)?;
    }
    let names = before
        .keys()
        .chain(after.keys().filter(|k| !before.contains_key(*k)));
    for name in names.filter(|name| before.get(*name) != after.get(*name)) {
        text = set(
            &text,
            (name.0.as_deref(), &name.1),
            after.get(name).map(String::as_str),
        )?;
    }
    toml::from_str::<LmForgeConfig>(&text).context("The changed config would not load")?;
    Ok(text)
}

/// Every setting that has a value, as TOML.
fn settings(config: &LmForgeConfig) -> Result<BTreeMap<(Option<String>, String), String>> {
    let text = toml::to_string(config).context("Failed to serialize config to TOML")?;
    let mut found = BTreeMap::new();
    for (key, item) in Document::parse(text.as_str())?.iter() {
        match item.as_table() {
            Some(table) => {
                for (inner, value) in table {
                    let name = (Some(key.to_string()), inner.to_string());
                    found.insert(name, value.to_string().trim().to_string());
                }
            }
            None => {
                let value = item.to_string().trim().to_string();
                found.insert((None, key.to_string()), value);
            }
        }
    }
    Ok(found)
}

/// Give a setting a value, or comment it out so that the default applies again.
pub fn set(text: &str, name: Name, value: Option<&str>) -> Result<String> {
    let (table, key) = name;
    let document = Document::parse(text).context("config.toml is not valid TOML")?;
    let parent: Option<&dyn TableLike> = match table {
        Some(table) => document.get(table).and_then(Item::as_table_like),
        None => Some(document.as_table()),
    };
    let present = parent.and_then(|parent| parent.get_key_value(key));
    let inline = table.is_some_and(|t| document.get(t).is_some_and(Item::is_inline_table));

    let Some(value) = value else {
        return match present.and_then(|(key, item)| Some((key.span()?, item.span()?))) {
            None => Ok(text.to_string()),
            Some(_) if inline => {
                let mut document: DocumentMut = text.parse()?;
                if let Some(parent) = table.and_then(|t| document[t].as_table_like_mut()) {
                    parent.remove(key);
                }
                Ok(document.to_string())
            }
            Some((key, value)) => {
                let from = text[..key.start].rfind('\n').map_or(0, |end| end + 1);
                let commented = text[from..value.end].replace('\n', "\n#");
                Ok(format!(
                    "{}#{commented}{}",
                    &text[..from],
                    &text[value.end..]
                ))
            }
        };
    };
    if let Some(span) = present.and_then(|(_, item)| item.span()) {
        return Ok(format!(
            "{}{value}{}",
            &text[..span.start],
            &text[span.end..]
        ));
    }
    if let Some(line) = commented_line(text, name) {
        return Ok(format!(
            "{}{key} = {value}{}",
            &text[..line.start],
            &text[line.end..]
        ));
    }
    let mut document: DocumentMut = text.parse()?;
    let value: Value = value.parse()?;
    match table {
        Some(table) => document[table][key] = value.into(),
        None => document[key] = value.into(),
    }
    // A table that did not exist is created inline; a header reads better.
    if let Some(name) = table
        && !document.contains_table(name)
        && !inline
        && let Ok(created) = std::mem::take(&mut document[name]).into_table()
    {
        document[name] = Item::Table(created);
    }
    Ok(document.to_string())
}

/// Where the default config, or an earlier edit, has `#key = …` in this table.
fn commented_line(text: &str, (table, key): Name) -> Option<std::ops::Range<usize>> {
    let start = format!("#{key} = ");
    let mut current = None;
    let mut from = 0;
    for line in text.split_inclusive('\n') {
        let content = line.trim_end_matches(['\n', '\r']);
        if let Some(header) = content.strip_prefix('[') {
            current = Some(header.split(']').next()?.trim());
        } else if current == table && content.starts_with(&start) {
            return Some(from..from + content.len());
        }
        from += line.len();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "\
# My notes on this machine.
port = 9000 # the old one is taken

# Example: [\"https://tools.example.com\"]
#cors_allowed_origins = []

[resources]
# Leave some for Docker.
#max_gpu_memory_gb = 12.0
max_request_body_mb = 64

[orchestrator]
keep_alive = \"10m\"
";

    fn load(text: &str) -> LmForgeConfig {
        toml::from_str(text).unwrap()
    }

    fn change(text: &str, edit: impl FnOnce(&mut LmForgeConfig)) -> String {
        let before = load(text);
        let mut after = before.clone();
        edit(&mut after);
        let changed = apply(text, &before, &after).unwrap();
        assert_eq!(
            toml::to_string(&load(&changed)).unwrap(),
            toml::to_string(&after).unwrap()
        );
        changed
    }

    #[test]
    fn only_the_changed_line_differs() {
        let changed = change(FILE, |c| c.port = 9100);
        assert_eq!(changed, FILE.replace("9000", "9100"));
        assert_eq!(change(FILE, |_| {}), FILE);
    }

    #[test]
    fn a_setting_goes_to_its_commented_line_and_back() {
        let limited = change(FILE, |c| c.resources.max_gpu_memory_gb = Some(11.1));
        assert_eq!(
            limited,
            FILE.replace("#max_gpu_memory_gb = 12.0", "max_gpu_memory_gb = 11.1")
        );
        let free = change(&limited, |c| c.resources.max_gpu_memory_gb = None);
        assert_eq!(
            free,
            FILE.replace("max_gpu_memory_gb = 12.0", "max_gpu_memory_gb = 11.1")
        );
        let again = change(&free, |c| c.resources.max_gpu_memory_gb = Some(8.5));
        assert_eq!(again.matches("max_gpu_memory_gb").count(), 1);
    }

    #[test]
    fn a_setting_the_file_does_not_mention_is_added_to_its_table() {
        let changed = change(FILE, |c| {
            c.models_dir = Some(r"D:\models".into());
            c.resources.max_concurrent_requests = 9;
            c.speculative.draft_max = 8;
        });
        for kept in [
            "# My notes",
            "# Leave some for Docker.",
            "# the old one is taken",
        ] {
            assert!(changed.contains(kept), "{changed}");
        }
        assert!(
            changed.contains("\n[speculative]\ndraft_max = 8\n"),
            "{changed}"
        );
    }

    #[test]
    fn a_value_edited_by_hand_since_the_start_stays() {
        let before = load(FILE);
        let mut after = before.clone();
        after.orchestrator.keep_alive = "1h".into();
        let edited = FILE.replace("9000", "9999");
        let saved = apply(&edited, &before, &after).unwrap();
        assert_eq!(load(&saved).port, 9999);
        assert_eq!(load(&saved).orchestrator.keep_alive, "1h");
    }

    #[test]
    fn other_ways_to_write_the_same_file_work() {
        let limit = |c: &mut LmForgeConfig| c.resources.max_gpu_memory_gb = Some(3.0);
        let no_limit = |c: &mut LmForgeConfig| c.resources.max_gpu_memory_gb = None;
        for file in [
            "resources = { max_request_body_mb = 64, max_gpu_memory_gb = 2.0 } # one line\n",
            "resources.max_gpu_memory_gb = 2.0\nport = 9000\n",
            "[resources]\r\nmax_gpu_memory_gb = 2.0\r\n",
            "",
        ] {
            change(file, limit);
            change(file, no_limit);
        }
        let networks = "trusted_networks = [\n  \"10.0.0.0/8\", # office\n]\nport = 9000\n";
        change(networks, |c| {
            c.trusted_networks = LmForgeConfig::default().trusted_networks
        });
        assert_eq!(
            set(networks, (None, "trusted_networks"), None).unwrap(),
            "#trusted_networks = [\n#  \"10.0.0.0/8\", # office\n#]\nport = 9000\n"
        );
    }

    #[test]
    fn a_broken_file_is_an_error_and_not_overwritten() {
        let config = LmForgeConfig::default();
        let error = apply("port = = 1", &config, &config).unwrap_err();
        assert!(error.to_string().contains("not valid TOML"));
    }
}
