//! visaparse - Parse Finvoice XML credit card statement files.
//!
//! This CLI tool parses Finvoice XML credit card statement files and generates
//! CSV and Excel reports with purchase data and statistics.

mod config;
mod terminal;

use std::io;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use cli_tools_common::CompletionArgs;
use cli_tools_visaparse::{
    VisaItem, calculate_totals_for_each_name, compute_statistics, discover_xml_files, parse_statement_file,
    report_paths, write_to_csv, write_to_excel,
};
use colored::Colorize;

pub use crate::config::Config;
use crate::terminal::{TerminalRenderOptions, detect_terminal_width, render_statistics};

/// Command line arguments for visaparse.
#[derive(Parser, Debug)]
#[command(
    author,
    version = cli_tools_version::VERSION_INFO,
    name = env!("CARGO_BIN_NAME"),
    about = "Parse Finvoice XML credit card statement files"
)]
pub struct VisaParseArgs {
    /// Subcommand to run instead of the default action.
    #[command(subcommand)]
    command: Option<VisaParseCommand>,

    /// Optional input directory or XML file path.
    #[arg(value_hint = clap::ValueHint::AnyPath)]
    pub path: Option<PathBuf>,

    /// Optional output path (default is the input directory).
    #[arg(short, long, name = "OUTPUT_PATH")]
    pub output: Option<String>,

    /// Only print information without writing to file.
    #[arg(short, long)]
    pub print: bool,

    /// How many total sums to print with verbose output.
    #[arg(short, long)]
    pub number: Option<usize>,

    /// Disable Unicode bar charts and sparklines in terminal output.
    #[arg(short = 'G', long)]
    pub no_charts: bool,

    /// Print verbose output.
    #[arg(short, long, global = true)]
    pub verbose: bool,
}

/// Subcommands for visaparse.
#[derive(Subcommand, Debug)]
enum VisaParseCommand {
    /// Generate shell completion script.
    #[command(name = "completion")]
    Completion(CompletionArgs),
}

fn main() -> Result<()> {
    let args = VisaParseArgs::parse();
    if let Some(VisaParseCommand::Completion(completion)) = &args.command {
        return completion.generate::<VisaParseArgs>(args.verbose, env!("CARGO_BIN_NAME"));
    }
    let config = Config::from_args(&args)?;
    run_default_parse(&config)
}

/// Parse statements from the configured path, print summary statistics, and write reports.
fn run_default_parse(config: &Config) -> Result<()> {
    if config.input_path.is_file() {
        println!(
            "{}",
            format!("Parsing file: {}", config.input_path.display())
                .bold()
                .magenta()
        );
    } else {
        println!(
            "{}",
            format!("Parsing files from: {}", config.input_path.display())
                .bold()
                .magenta()
        );
    }

    let (root, files) = discover_xml_files(&config.input_path)?;
    if files.is_empty() {
        bail!("{}", "No XML files to parse".red());
    }

    let num_files = files.len();
    let digits = num_files.checked_ilog10().map_or(1, |magnitude| magnitude as usize + 1);
    let mut items: Vec<VisaItem> = Vec::new();
    let mut statements_meta = Vec::with_capacity(num_files);

    for (index, file) in files.iter().enumerate() {
        print!(
            "{}",
            format!(
                "{:>0width$}: {}",
                index + 1,
                cli_tools_common::get_relative_path_or_filename(file, &root),
                width = digits
            )
            .bold()
        );
        let statement = parse_statement_file(file, &config.rules)?;
        if statement.items.is_empty() {
            println!(" ({})", "0".yellow());
        } else {
            println!(" ({})", format!("{}", statement.items.len()).cyan());
            if config.verbose {
                for item in &statement.items {
                    println!("  {item}");
                }
            }
            items.extend(statement.items);
        }
        statements_meta.push(statement.metadata);
    }

    items.sort_unstable();
    println!(
        "Found {} items from {}",
        items.len(),
        if num_files > 1 {
            format!("{num_files} files")
        } else {
            "1 file".to_string()
        }
    );

    let stats = compute_statistics(&items, &statements_meta, &config.rules, &[]);
    let render_options = TerminalRenderOptions {
        width: detect_terminal_width(),
        show_charts: !config.no_charts,
        top_merchants: config.number,
        verbose: config.verbose,
    };
    render_statistics(&mut io::stdout().lock(), &stats, render_options)?;

    let totals = calculate_totals_for_each_name(&items);
    if !config.print {
        let (csv_path, workbook_path) = report_paths(&config.output_path);
        println!("{}", format!("Writing data to CSV:   {}", csv_path.display()).green());
        write_to_csv(&items, &csv_path)?;
        if items.is_empty() {
            match std::fs::remove_file(&workbook_path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("Failed to remove stale workbook: {}", workbook_path.display()));
                }
            }
        } else {
            println!(
                "{}",
                format!("Writing data to Excel: {}", workbook_path.display()).green()
            );
            write_to_excel(&items, &totals, &config.rules.filter_prefixes, &workbook_path)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod test_args {
    use clap::CommandFactory;
    use clap_complete::Shell;

    use super::*;

    #[test]
    fn parses_defaults_and_combined_flags() {
        let defaults = VisaParseArgs::try_parse_from(["visaparse"]).expect("default arguments should parse");
        assert!(defaults.command.is_none());
        assert!(defaults.path.is_none());
        assert!(defaults.output.is_none());
        assert!(!defaults.print);
        assert!(defaults.number.is_none());
        assert!(!defaults.verbose);

        let combined =
            VisaParseArgs::try_parse_from(["visaparse", "statements", "-o", "out.csv", "-p", "-n", "12", "-v"])
                .expect("combined arguments should parse");
        assert_eq!(combined.path, Some(PathBuf::from("statements")));
        assert_eq!(combined.output.as_deref(), Some("out.csv"));
        assert!(combined.print);
        assert_eq!(combined.number, Some(12));
        assert!(combined.verbose);
    }

    #[test]
    fn parses_completion_and_has_valid_command_definition() {
        let args = VisaParseArgs::try_parse_from(["visaparse", "completion", "bash", "--install"])
            .expect("completion should parse");
        assert!(matches!(
            args.command,
            Some(VisaParseCommand::Completion(CompletionArgs {
                shell: Shell::Bash,
                install: true
            }))
        ));
        VisaParseArgs::command().debug_assert();
    }
}
