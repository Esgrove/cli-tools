//! Interactive questions of the add workflow.
//!
//! Asks for a new output name before adding, offers to rename torrents that already exist in qBittorrent,
//! and confirms adding a torrent whose file is already in the downloaded directory.

use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result};
use colored::Colorize;

use cli_tools_qtorrent::{TorrentAdder, TorrentInfo};

use super::QTorrent;
use super::printer::EventPrinter;

impl QTorrent {
    /// Warn about an existing torrent file in the downloaded directory and ask whether to continue.
    pub(super) fn confirm_downloaded_collision(&self, existing: &Path, prompt: &str) -> Result<bool> {
        cli_tools_common::print_yellow!(
            "A torrent file with the same name already exists in the downloaded directory:\n  {}",
            existing.display()
        );

        if self.config.yes {
            return Ok(true);
        }

        cli_tools_common::get_user_confirmation(prompt, false)
            .map_err(|error| anyhow::anyhow!("Failed to get confirmation: {error}"))
    }

    /// Prompt user to rename an existing torrent in qBittorrent.
    ///
    /// Returns `Some(new_name)` if the torrent was renamed, `None` if skipped.
    pub(super) async fn prompt_rename_existing(
        &self,
        info: &TorrentInfo,
        existing_name: &str,
        adder: &TorrentAdder<'_>,
        printer: &mut EventPrinter,
    ) -> Result<Option<String>> {
        if self.config.yes || self.config.skip_existing {
            // With --yes or --skip-existing flag, skip rename prompt for existing torrents
            return Ok(None);
        }

        let (normalized_suggested, normalized_internal) = self.names.rename_options(info);

        // Skip if existing name already matches suggestion
        let matches_suggested = existing_name == normalized_suggested;
        let matches_internal = normalized_internal.as_ref().is_some_and(|name| existing_name == name);
        if matches_suggested || matches_internal {
            println!("  {}", "Name already matches suggestion.".dimmed());
            return Ok(None);
        }

        let show_internal = normalized_internal
            .as_ref()
            .is_some_and(|internal| internal != &normalized_suggested);

        println!(
            "  {} [{}]",
            "Rename existing?".cyan(),
            "press Enter to skip, or type new name".dimmed()
        );
        println!("  {} {}", "1:".dimmed(), normalized_suggested.green());
        if let Some(ref internal) = normalized_internal
            && show_internal
        {
            println!("  {} {}", "2:".dimmed(), internal.green());
        }
        let input = read_choice()?;
        if input.is_empty() {
            println!("  {}", "Skipped.".dimmed());
            return Ok(None);
        }

        let new_name =
            self.resolve_rename_input(&input, info, normalized_suggested, normalized_internal, show_internal);

        if new_name.is_empty() {
            println!("  {}", "Empty name after sanitization, skipped.".yellow());
            return Ok(None);
        }

        adder.rename_existing(info, existing_name, &new_name, printer).await?;

        Ok(Some(new_name))
    }

    /// Prompt user to rename the output name for a torrent.
    ///
    /// Shows both the suggested name (from torrent filename) and the formatted internal name,
    /// allowing the user to choose or enter a custom name.
    /// Returns `Some(new_name)` if the user wants to rename, `None` to keep original.
    pub(super) fn prompt_rename(&self, info: &TorrentInfo) -> Result<Option<String>> {
        let (normalized_suggested, normalized_internal) = self.names.rename_options(info);
        if self.config.yes {
            if self.config.auto_rename && !normalized_suggested.is_empty() {
                return Ok(Some(normalized_suggested));
            }
            return Ok(None);
        }

        let label = if info.effective_is_multi_file {
            "Rename folder?"
        } else {
            "Rename file?"
        };

        let show_internal = normalized_internal
            .as_ref()
            .is_some_and(|internal| internal != &normalized_suggested);

        println!(
            "{} [{}]",
            label.cyan(),
            "press Enter to skip, or type new name".dimmed()
        );
        println!("  {} {}", "1:".dimmed(), normalized_suggested.green());
        if let Some(ref internal) = normalized_internal
            && show_internal
        {
            println!("  {} {}", "2:".dimmed(), internal.green());
        }
        let input = read_choice()?;
        if input.is_empty() {
            return Ok(None);
        }

        let selected_name =
            self.resolve_rename_input(&input, info, normalized_suggested, normalized_internal, show_internal);

        if selected_name.is_empty() {
            println!("  {}", "Empty name after sanitization, keeping original.".yellow());
            return Ok(None);
        }

        let new_name_label = if info.effective_is_multi_file {
            "New folder name:"
        } else {
            "New file name:"
        };
        println!("  {} {}", new_name_label.dimmed(), selected_name.green());
        Ok(Some(selected_name))
    }

    /// Resolve a user's numbered choice ("1", "2") or custom rename text against the normalized options.
    fn resolve_rename_input(
        &self,
        input: &str,
        info: &TorrentInfo,
        normalized_suggested: String,
        normalized_internal: Option<String>,
        show_internal: bool,
    ) -> String {
        match input {
            "1" => normalized_suggested,
            "2" if show_internal => normalized_internal.unwrap_or(normalized_suggested),
            _ => self.names.custom_output_name(input, info, &normalized_suggested),
        }
    }
}

/// Ask for a numbered choice or a new name and return the trimmed input.
fn read_choice() -> Result<String> {
    print!("  {} ", "Choice or name:".dimmed());
    io::stdout().flush().context("Failed to flush stdout")?;

    let mut input = String::new();
    io::stdin().read_line(&mut input).context("Failed to read input")?;
    Ok(input.trim().to_string())
}

#[cfg(test)]
mod test_prompt_rename_options {
    use clap::Parser;
    use serde_bytes::ByteBuf;
    use tempfile::TempDir;

    use cli_tools_qtorrent::torrent::{Info, Torrent};

    use crate::QtorrentArgs;
    use crate::config::{Config, QtorrentConfig};

    use super::*;

    #[test]
    fn option_one_and_option_two_preserve_extension_and_date() -> Result<()> {
        let temp = TempDir::new()?;
        let mut torrent = Torrent::default();
        torrent.info = Info {
            name: Some("InternalName".to_string()),
            length: Some(1_000_000),
            piece_length: 262_144,
            pieces: ByteBuf::from(vec![0_u8; 20]),
            ..Info::default()
        };
        let path = temp.path().join("Friendly.2024.01.15.mp4.torrent");
        std::fs::write(&path, serde_bencode::to_bytes(&torrent)?)?;

        let root = temp.path().to_string_lossy().into_owned();
        let args = QtorrentArgs::try_parse_from(["qtorrent", &root])?;
        let app = QTorrent::from_config(
            Config::from_args_with_user_config(args, QtorrentConfig::default()),
            None,
        );
        let torrents = app.parse_torrents(&[path]);
        let info = &torrents[0];

        let (suggested, internal) = app.names.rename_options(info);
        let show_internal = internal.as_ref().is_some_and(|name| name != &suggested);
        assert!(show_internal);

        let choice_one = app.resolve_rename_input("1", info, suggested.clone(), internal.clone(), show_internal);
        let choice_two = app.resolve_rename_input("2", info, suggested, internal, show_internal);
        assert_eq!(choice_one, "Friendly.2024.01.15.mp4");
        assert_eq!(choice_two, "InternalName.2024.01.15.mp4");
        Ok(())
    }
}
