//! Saving changed settings to the user config file, which also belongs to the other tools.
//!
//! Only the values that changed are written, so the comments, the order, and everything else in the file stay.

use std::fs;
use std::io;
use std::path::Path;

use anyhow::{Context as _, Result};
use cli_tools_common::{config_path, write_atomically};
use toml_edit::{DocumentMut, Item, Table, TableLike};

use crate::config::{CONFIG_SECTION, FilemoveConfig};

/// Save the settings that differ between two configurations to the user config file, which is created when missing.
///
/// # Errors
/// Returns an error if there is no config file to use, or it cannot be read, understood, or written.
pub fn save_changes(previous: &FilemoveConfig, changed: &FilemoveConfig) -> Result<()> {
    let path = config_path().context("The config file is turned off")?;
    save_changes_at(&path, previous, changed)
        .with_context(|| format!("Failed to save the settings to {}", path.display()))
}

/// Save the settings that differ to the config file at `path`.
///
/// # Errors
/// Returns an error if the file cannot be read, understood, or written.
pub fn save_changes_at(path: &Path, previous: &FilemoveConfig, changed: &FilemoveConfig) -> Result<()> {
    // The file can be a link into a repository of dotfiles, which has to stay one.
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    let updated = update_content(&content, previous, changed)?;
    if updated == content {
        return Ok(());
    }
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    write_atomically(path, updated.as_bytes())?;
    Ok(())
}

/// Write the settings that differ into the text of a config file.
///
/// # Errors
/// Returns an error if the text is not valid.
pub fn update_content(content: &str, previous: &FilemoveConfig, changed: &FilemoveConfig) -> Result<String> {
    let mut document: DocumentMut = content.parse()?;
    let section = document
        .entry(CONFIG_SECTION)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .with_context(|| format!("\"{CONFIG_SECTION}\" is not a section"))?;
    merge(
        section,
        to_document(previous)?.as_table(),
        to_document(changed)?.as_table(),
    )?;
    Ok(document.to_string())
}

/// The settings as a document of their own.
fn to_document(config: &FilemoveConfig) -> Result<DocumentMut> {
    Ok(toml::to_string(config)?.parse()?)
}

/// Bring the values of `target` that differ between the two other tables in line with `changed`.
fn merge(target: &mut dyn TableLike, previous: &dyn TableLike, changed: &dyn TableLike) -> Result<()> {
    let empty = Table::new();
    for (key, item) in changed.iter() {
        let before = previous.get(key);
        if item.is_value() && before.is_some_and(|before| before.to_string() == item.to_string()) {
            // The file may leave out a default, or hold another value by now.
            continue;
        }
        if let Some(values) = item.as_table() {
            let is_present = target.contains_key(key);
            let mut new = Table::new();
            new.set_implicit(true);
            let nested = target
                .entry(key)
                .or_insert(Item::Table(new))
                .as_table_like_mut()
                .with_context(|| format!("\"{key}\" is not a table"))?;
            merge(nested, before.and_then(Item::as_table).unwrap_or(&empty), values)?;
            if !is_present && nested.is_empty() {
                target.remove(key);
            }
        } else if let (Some(old), Some(value)) = (target.get_mut(key).and_then(Item::as_value_mut), item.as_value()) {
            // The spaces and the comment around the value stay.
            let surroundings = old.decor().clone();
            *old = value.clone();
            *old.decor_mut() = surroundings;
        } else {
            target.insert(key, item.clone());
        }
    }
    for (key, item) in previous.iter() {
        if changed.contains_key(key) {
            continue;
        }
        // Only the known values of a table that is gone are removed, like the limits of one drive type.
        match (item.as_table(), target.get_mut(key).and_then(Item::as_table_like_mut)) {
            (Some(values), Some(nested)) => {
                merge(nested, values, &empty)?;
                if nested.is_empty() {
                    target.remove(key);
                }
            }
            _ => {
                target.remove(key);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod test_update_content {
    use std::num::NonZeroUsize;

    use cli_tools_common::parse_user_config_section;

    use super::*;
    use crate::drives::{DriveType, LimitOverrides};
    use crate::options::{ConflictPolicy, VerifyMode};

    const CONTENT: &str = r#"# Shared by all tools
[dots]
debug = true

[filemove]
# Compare the whole files
verify = "hash" # slow but safe
max_jobs = 4

[filemove.drives]
# The backup disk
"B:" = "hdd"

[thumbs]
cols = 3
"#;

    fn parse(content: &str) -> FilemoveConfig {
        parse_user_config_section(content, CONFIG_SECTION).unwrap()
    }

    #[test]
    fn only_the_changed_values_differ_in_the_file() {
        let previous = parse(CONTENT);
        let mut changed = previous.clone();
        changed.verify = VerifyMode::Size;
        changed.max_jobs = None;
        changed.drives.insert("C:".to_string(), DriveType::Nvme);
        let updated = update_content(CONTENT, &previous, &changed).unwrap();
        assert_eq!(
            updated,
            CONTENT
                .replace(r#"verify = "hash""#, r#"verify = "size""#)
                .replace("max_jobs = 4\n", "")
                .replace("\"B:\" = \"hdd\"\n", "\"B:\" = \"hdd\"\n\"C:\" = \"nvme\"\n")
        );
        assert_eq!(parse(&updated), changed);
    }

    #[test]
    fn a_missing_section_is_added() {
        let previous = FilemoveConfig::default();
        let changed = FilemoveConfig {
            conflict: ConflictPolicy::Rename,
            drive_types: [(
                DriveType::Hdd,
                LimitOverrides {
                    threads: NonZeroUsize::new(1),
                    ..LimitOverrides::default()
                },
            )]
            .into(),
            ..FilemoveConfig::default()
        };
        for content in ["", "[dots]\ndebug = true\n"] {
            let updated = update_content(content, &previous, &changed).unwrap();
            assert!(updated.starts_with(content));
            assert_eq!(parse(&updated), changed, "{updated}");
            let reverted = update_content(&updated, &changed, &previous).unwrap();
            assert_eq!(parse(&reverted), previous, "{reverted}");
        }
    }

    #[test]
    fn inline_tables_stay_inline() {
        let content = "[filemove]\ndrives = { \"B:\" = \"hdd\" }\n";
        let previous = parse(content);
        let mut changed = previous.clone();
        changed.drives.insert("B:".to_string(), DriveType::Ssd);
        let updated = update_content(content, &previous, &changed).unwrap();
        assert_eq!(updated, content.replace("hdd", "ssd"));
    }

    #[test]
    fn the_same_settings_change_nothing() {
        let config = parse(CONTENT);
        assert_eq!(update_content(CONTENT, &config, &config).unwrap(), CONTENT);
    }

    #[test]
    fn a_broken_file_is_not_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cli-tools.toml");
        fs::write(&path, "[filemove").unwrap();
        let changed = FilemoveConfig {
            unattended: true,
            ..FilemoveConfig::default()
        };
        save_changes_at(&path, &FilemoveConfig::default(), &changed).unwrap_err();
        assert_eq!(fs::read_to_string(&path).unwrap(), "[filemove");
    }

    #[test]
    fn a_missing_file_is_created_with_its_directory() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config/cli-tools.toml");
        let changed = FilemoveConfig {
            unattended: true,
            ..FilemoveConfig::default()
        };
        save_changes_at(&path, &FilemoveConfig::default(), &changed).unwrap();
        assert_eq!(parse(&fs::read_to_string(&path).unwrap()), changed);
    }
}
