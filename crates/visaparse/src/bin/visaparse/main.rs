//! visaparse - Parse Finvoice XML credit card statement files.
//!
//! Parses Finvoice XML statements, stores them incrementally in `cli-tools.redb`,
//! renders terminal statistics and Unicode charts, and exports CSV, Excel,
//! and self-contained offline interactive HTML reports across one or more years.

mod config;
mod terminal;

use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use cli_tools_common::CompletionArgs;
use cli_tools_visaparse::{
    ReconciliationWarning, VisaDatabase, VisaItem, compute_statistics, deduplicate_statements, discover_xml_files,
    format_cents_finnish, format_cents_grouped_euro, parse_statement_file, parse_statement_files, resolve_report_paths,
    write_html_report, write_to_csv, write_to_excel,
};
use colored::Colorize;

pub use crate::config::{Config, VisaParseConfig, build_date_filter};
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

    /// How many top merchant totals to print in terminal output.
    #[arg(short, long)]
    pub number: Option<usize>,

    /// Also generate an interactive offline HTML report.
    #[arg(short = 'H', long)]
    pub html: bool,

    /// Skip syncing parsed statements into `cli-tools.redb`.
    #[arg(short = 'D', long)]
    pub no_db: bool,

    /// Disable Unicode bar charts and sparklines in terminal output.
    #[arg(short = 'G', long)]
    pub no_charts: bool,

    /// Print verbose output.
    #[arg(short, long, global = true)]
    pub verbose: bool,
}

/// Arguments for `visaparse import`.
#[derive(Args, Debug)]
struct ImportArgs {
    /// Input directory or XML file path (default is the current directory).
    #[arg(value_hint = clap::ValueHint::AnyPath)]
    path: Option<PathBuf>,

    /// Force re-parsing XML files that are already up to date in the database.
    #[arg(short, long)]
    reparse: bool,
}

/// Shared filter flags used by `report` and `stats`.
#[derive(Args, Debug)]
struct FilterArgs {
    /// Filter to one or more calendar years (repeatable).
    #[arg(short, long)]
    year: Vec<i32>,

    /// Include all stored years explicitly.
    #[arg(short, long)]
    all_years: bool,

    /// Inclusive start month in `YYYY-MM` format.
    #[arg(short, long, value_name = "YYYY-MM")]
    from: Option<String>,

    /// Inclusive end month in `YYYY-MM` format.
    #[arg(short, long, value_name = "YYYY-MM")]
    to: Option<String>,

    /// Filter to one or more spending categories (repeatable, case-insensitive).
    #[arg(short = 'C', long)]
    category: Vec<String>,

    /// Filter to merchants matching this case-insensitive substring.
    #[arg(short, long)]
    merchant: Option<String>,
}

/// Arguments for `visaparse report`.
#[derive(Args, Debug)]
struct ReportArgs {
    /// Date, category, and merchant filters.
    #[command(flatten)]
    filter: FilterArgs,

    /// Output directory or report file path (default is the current directory).
    #[arg(short, long, name = "OUTPUT_PATH")]
    output: Option<String>,

    /// Write an interactive offline HTML report.
    #[arg(short = 'H', long)]
    html: bool,

    /// Write an Excel workbook (`.xlsx`).
    #[arg(short = 'x', long)]
    excel: bool,

    /// Write a CSV file (`.csv`).
    #[arg(short = 'c', long)]
    csv: bool,

    /// Print terminal statistics without writing files.
    #[arg(short, long)]
    print: bool,

    /// How many top merchant totals to print in terminal output.
    #[arg(short, long)]
    number: Option<usize>,

    /// Disable Unicode bar charts and sparklines in terminal output.
    #[arg(short = 'G', long)]
    no_charts: bool,
}

/// Arguments for `visaparse stats`.
#[derive(Args, Debug)]
struct StatsArgs {
    /// Optional XML file or directory (reads stored data from `cli-tools.redb` when omitted).
    #[arg(value_hint = clap::ValueHint::AnyPath)]
    path: Option<PathBuf>,

    /// Date, category, and merchant filters.
    #[command(flatten)]
    filter: FilterArgs,

    /// How many top merchant totals to print.
    #[arg(short, long)]
    number: Option<usize>,

    /// Output structured statistics as JSON.
    #[arg(short, long)]
    json: bool,

    /// Disable Unicode bar charts and sparklines in terminal output.
    #[arg(short = 'G', long)]
    no_charts: bool,
}

/// Arguments for `visaparse status`.
#[derive(Args, Debug)]
struct StatusArgs {
    /// Remove stored statements whose source XML file no longer exists on disk.
    #[arg(short = 'P', long)]
    prune_missing: bool,

    /// Delete all stored visaparse statements and transactions from `cli-tools.redb`.
    #[arg(short, long)]
    clear: bool,

    /// Output database status as JSON.
    #[arg(short, long)]
    json: bool,
}

/// Subcommands for visaparse.
#[derive(Subcommand, Debug)]
enum VisaParseCommand {
    /// Incrementally import XML statements into `cli-tools.redb`.
    #[command(name = "import")]
    Import(ImportArgs),

    /// Generate HTML, Excel, or CSV reports from stored `cli-tools.redb` data.
    #[command(name = "report")]
    Report(ReportArgs),

    /// Print terminal statistics and charts from `cli-tools.redb` or an XML path.
    #[command(name = "stats")]
    Stats(StatsArgs),

    /// Inspect or maintain stored statement data in `cli-tools.redb`.
    #[command(name = "status")]
    Status(StatusArgs),

    /// Migrate legacy `SQLite` statement data into `cli-tools.redb` without importing new XML files.
    #[command(name = "migrate")]
    Migrate,

    /// Generate shell completion script.
    #[command(name = "completion")]
    Completion(CompletionArgs),
}

fn main() -> Result<()> {
    let args = VisaParseArgs::parse();
    match &args.command {
        Some(VisaParseCommand::Completion(completion)) => {
            completion.generate::<VisaParseArgs>(args.verbose, env!("CARGO_BIN_NAME"))
        }
        Some(VisaParseCommand::Import(import_args)) => run_import(import_args, args.verbose),
        Some(VisaParseCommand::Report(report_args)) => run_report(report_args, args.verbose),
        Some(VisaParseCommand::Stats(stats_args)) => run_stats(stats_args, args.verbose),
        Some(VisaParseCommand::Status(status_args)) => run_status(status_args),
        Some(VisaParseCommand::Migrate) => run_migrate(),
        None => {
            let config = Config::from_args(&args)?;
            run_default_parse(&config)
        }
    }
}

/// Parse statements from the configured path, optionally sync into `cli-tools.redb`,
/// print terminal statistics and charts, and write requested report files.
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
    let mut parsed_statements = Vec::with_capacity(num_files);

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
        }
        parsed_statements.push(statement);
    }

    let deduplicated = deduplicate_statements(parsed_statements);
    let mut items: Vec<VisaItem> = Vec::new();
    let mut statements_meta = Vec::with_capacity(deduplicated.statements.len());
    for statement in deduplicated.statements {
        items.extend(statement.items);
        statements_meta.push(statement.metadata);
    }

    items.sort_unstable();
    println!(
        "Found {} items from {}",
        items.len(),
        if statements_meta.len() == 1 {
            "1 file".to_string()
        } else {
            format!("{} files", statements_meta.len())
        }
    );

    let mut extra_warnings = deduplicated.duplicate_warnings;
    if !config.no_db && !config.print {
        let sync_warnings = sync_statements_to_default_db(&files, &config.rules, config.verbose)?;
        for warning in sync_warnings {
            if !extra_warnings.contains(&warning) {
                extra_warnings.push(warning);
            }
        }
    }

    let stats = compute_statistics(&items, &statements_meta, &config.rules, &extra_warnings);
    let render_options = TerminalRenderOptions {
        width: detect_terminal_width(),
        show_charts: !config.no_charts,
        top_merchants: config.number,
        verbose: config.verbose,
    };
    render_statistics(&mut io::stdout().lock(), &stats, render_options)?;

    if !config.print {
        write_default_reports(config, &items, &stats)?;
    }

    Ok(())
}

/// Write CSV, Excel, and optional HTML reports for the default parse workflow.
fn write_default_reports(
    config: &Config,
    items: &[VisaItem],
    stats: &cli_tools_visaparse::VisaStatistics,
) -> Result<()> {
    let paths = resolve_report_paths(&config.output_path);
    let output_is_html = config
        .output_path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"));
    let write_html = config.html || output_is_html;

    println!("{}", format!("Writing data to CSV:   {}", paths.csv.display()).green());
    write_to_csv(items, &paths.csv)?;
    if items.is_empty() {
        remove_if_exists(&paths.excel)?;
    } else {
        println!(
            "{}",
            format!("Writing data to Excel: {}", paths.excel.display()).green()
        );
        write_to_excel(items, stats, &config.rules.filter_prefixes, &paths.excel)?;
    }
    if write_html {
        let title = report_title(stats);
        println!("{}", format!("Writing HTML report:   {}", paths.html.display()).green());
        write_html_report(items, stats, &config.rules, &title, &paths.html)?;
    }
    Ok(())
}

/// Incrementally import XML statements into `cli-tools.redb`.
fn run_import(args: &ImportArgs, verbose: bool) -> Result<()> {
    let user_config = VisaParseConfig::get_user_config()?;
    let rules = user_config.processing_rules();
    let input_path = cli_tools_common::resolve_input_path(args.path.as_deref())?;
    let (_root, files) = discover_xml_files(&input_path)?;
    if files.is_empty() {
        bail!("{}", "No XML files to import".red());
    }

    let mut database = VisaDatabase::open_default()?;
    let summary = database.sync_files(&files, &rules, args.reparse)?;
    println!(
        "{}",
        format!(
            "Imported {} file(s): {} added, {} updated, {} skipped, {} duplicates",
            files.len(),
            summary.added,
            summary.updated,
            summary.skipped,
            summary.duplicates
        )
        .green()
    );

    for warning in &summary.warnings {
        print_reconciliation_warning(warning);
    }

    if verbose || user_config.verbose {
        let status = database.status()?;
        println!(
            "Stored in database: {} statement(s), {} item(s), years: {}",
            status.statement_count,
            status.item_count,
            format_years(&status.years)
        );
    }

    Ok(())
}

/// Generate HTML, Excel, or CSV reports directly from `cli-tools.redb`.
fn run_report(args: &ReportArgs, verbose: bool) -> Result<()> {
    let user_config = VisaParseConfig::get_user_config()?;
    let rules = user_config.processing_rules();
    let filter = build_date_filter(
        &args.filter.year,
        args.filter.all_years,
        args.filter.from.as_deref(),
        args.filter.to.as_deref(),
        &args.filter.category,
        args.filter.merchant.as_deref(),
    )?;

    if let Some(pending) = VisaDatabase::pending_migration_default()? {
        bail!("{}", pending.format_message("visaparse", "visaparse migrate"));
    }
    let Some(database) = VisaDatabase::open_read_only_default()? else {
        bail!("No stored visaparse data found in cli-tools.redb. Run `visaparse import <path>` first.");
    };
    let items = database.query_items(&filter, &rules)?;
    let statements = database.query_statements(&filter)?;
    if items.is_empty() {
        bail!("No stored transactions match the selected filter.");
    }

    let stats = compute_statistics(&items, &statements, &rules, &[]);
    let render_options = TerminalRenderOptions {
        width: detect_terminal_width(),
        show_charts: !(args.no_charts || user_config.no_charts),
        top_merchants: user_config.resolve_number(args.number),
        verbose: verbose || user_config.verbose,
    };
    render_statistics(&mut io::stdout().lock(), &stats, render_options)?;

    if args.print {
        return Ok(());
    }

    let current_dir = std::env::current_dir().context("Failed to determine current directory")?;
    let output_path = cli_tools_common::resolve_output_path(args.output.as_deref(), &current_dir)?;
    let paths = resolve_report_paths(&output_path);
    let (write_html, write_excel, write_csv) = resolve_report_formats(args, &output_path);

    if write_html {
        let title = report_title(&stats);
        println!("{}", format!("Writing HTML report:   {}", paths.html.display()).green());
        write_html_report(&items, &stats, &rules, &title, &paths.html)?;
    }
    if write_excel {
        println!(
            "{}",
            format!("Writing data to Excel: {}", paths.excel.display()).green()
        );
        write_to_excel(&items, &stats, &rules.filter_prefixes, &paths.excel)?;
    }
    if write_csv {
        println!("{}", format!("Writing data to CSV:   {}", paths.csv.display()).green());
        write_to_csv(&items, &paths.csv)?;
    }

    Ok(())
}

/// Print terminal analytics or JSON statistics from `cli-tools.redb` or an explicit XML path.
fn run_stats(args: &StatsArgs, verbose: bool) -> Result<()> {
    let user_config = VisaParseConfig::get_user_config()?;
    let rules = user_config.processing_rules();
    let filter = build_date_filter(
        &args.filter.year,
        args.filter.all_years,
        args.filter.from.as_deref(),
        args.filter.to.as_deref(),
        &args.filter.category,
        args.filter.merchant.as_deref(),
    )?;

    let (items, statements, extra_warnings) = if let Some(ref input_arg) = args.path {
        let input_path = cli_tools_common::resolve_input_path(Some(input_arg.as_path()))?;
        let (_root, files) = discover_xml_files(&input_path)?;
        if files.is_empty() {
            bail!("{}", "No XML files to parse".red());
        }
        let parsed = parse_statement_files(&files, &rules)?;
        let deduplicated = deduplicate_statements(parsed);
        let mut parsed_items = Vec::new();
        let mut parsed_statements = Vec::with_capacity(deduplicated.statements.len());
        for statement in deduplicated.statements {
            parsed_items.extend(statement.items.into_iter().filter(|item| filter.matches_item(item)));
            if filter.matches_year_month(
                statement.metadata.statement_month.year,
                statement.metadata.statement_month.month,
            ) {
                parsed_statements.push(statement.metadata);
            }
        }
        parsed_items.sort_unstable();
        (parsed_items, parsed_statements, deduplicated.duplicate_warnings)
    } else {
        if let Some(pending) = VisaDatabase::pending_migration_default()? {
            bail!("{}", pending.format_message("visaparse", "visaparse migrate"));
        }
        let Some(database) = VisaDatabase::open_read_only_default()? else {
            bail!("No stored visaparse data found in cli-tools.redb. Pass a path or run `visaparse import <path>`.");
        };
        (
            database.query_items(&filter, &rules)?,
            database.query_statements(&filter)?,
            Vec::new(),
        )
    };

    let stats = compute_statistics(&items, &statements, &rules, &extra_warnings);
    if args.json {
        println!("{}", serde_json::to_string_pretty(&stats)?);
        return Ok(());
    }

    let render_options = TerminalRenderOptions {
        width: detect_terminal_width(),
        show_charts: !(args.no_charts || user_config.no_charts),
        top_merchants: user_config.resolve_number(args.number),
        verbose: verbose || user_config.verbose,
    };
    render_statistics(&mut io::stdout().lock(), &stats, render_options)
}

/// Explicitly migrate legacy `visaparse` `SQLite` statements into `cli-tools.redb`
/// without importing new XML files or pruning stored paths.
fn run_migrate() -> Result<()> {
    let database = VisaDatabase::open_default()?;
    let status = database.status()?;
    let requested = cli_tools_db::store::database_path()?;
    let resolved = cli_tools_db::store::resolve_unified_database_paths(&requested, &[])?;
    println!(
        "{}",
        format!(
            "Database ready at {}: {} statement(s), {} item(s)",
            resolved.destination.display(),
            status.statement_count,
            status.item_count
        )
        .green()
    );
    Ok(())
}

/// Inspect, prune, or clear stored statement data in `cli-tools.redb`.
fn run_status(args: &StatusArgs) -> Result<()> {
    if args.clear {
        let mut database = VisaDatabase::open_default()?;
        let removed = database.clear_all()?;
        println!(
            "{}",
            format!("Cleared {removed} stored statement(s) from cli-tools.redb").green()
        );
        return Ok(());
    }

    if args.prune_missing {
        let mut database = VisaDatabase::open_default()?;
        let pruned = database.prune_missing_statements()?;
        println!(
            "{}",
            format!("Pruned {pruned} missing statement(s) from cli-tools.redb").green()
        );
    }

    if let Some(pending) = VisaDatabase::pending_migration_default()? {
        bail!("{}", pending.format_message("visaparse", "visaparse migrate"));
    }

    let status = match VisaDatabase::open_read_only_default()? {
        Some(database) => database.status()?,
        None => cli_tools_visaparse::DatabaseStatus {
            statement_count: 0,
            item_count: 0,
            years: Vec::new(),
            earliest_date: None,
            latest_date: None,
            net_total_cents: 0,
            warnings: Vec::new(),
        },
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }

    println!("{}", "visaparse database status".bold());
    println!("  Statements: {}", status.statement_count);
    println!("  Items:      {}", status.item_count);
    println!("  Years:      {}", format_years(&status.years));
    if let (Some(earliest), Some(latest)) = (&status.earliest_date, &status.latest_date) {
        println!("  Date range: {earliest} .. {latest}");
    }
    println!(
        "  Net total:  {}",
        format_cents_grouped_euro(status.net_total_cents).yellow()
    );

    for warning in &status.warnings {
        print_reconciliation_warning(warning);
    }

    Ok(())
}

/// Choose which output formats `visaparse report` should write based on explicit flags or output extension.
fn resolve_report_formats(args: &ReportArgs, output_path: &Path) -> (bool, bool, bool) {
    if args.html || args.excel || args.csv {
        return (args.html, args.excel, args.csv);
    }
    match output_path.extension().and_then(|ext| ext.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("xlsx") => (false, true, false),
        Some(ext) if ext.eq_ignore_ascii_case("csv") => (false, false, true),
        _ => (true, false, false),
    }
}

/// Build a descriptive report title reflecting the covered year span.
fn report_title(stats: &cli_tools_visaparse::VisaStatistics) -> String {
    match (stats.yearly.first(), stats.yearly.last()) {
        (Some(first), Some(last)) if first.year == last.year => format!("Visa Report {}", first.year),
        (Some(first), Some(last)) => format!("Visa Report {}-{}", first.year, last.year),
        _ => "Visa Report".to_string(),
    }
}

/// Format a list of years for terminal display.
fn format_years(years: &[i32]) -> String {
    if years.is_empty() {
        "none".to_string()
    } else {
        years.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
    }
}

/// Sync parsed XML files into `cli-tools.redb`, returning any sync warnings without aborting if the DB is disabled.
fn sync_statements_to_default_db(
    files: &[PathBuf],
    rules: &cli_tools_visaparse::ProcessingRules,
    verbose: bool,
) -> Result<Vec<ReconciliationWarning>> {
    match VisaDatabase::open_default() {
        Ok(mut database) => {
            let sync = database.sync_files(files, rules, false)?;
            if verbose {
                println!(
                    "{}",
                    format!(
                        "Database sync: {} added, {} updated, {} skipped, {} duplicates",
                        sync.added, sync.updated, sync.skipped, sync.duplicates
                    )
                    .dimmed()
                );
            }
            Ok(sync.warnings)
        }
        Err(error) => {
            cli_tools_common::print_yellow!("Skipping cli-tools.redb sync: {error}");
            Ok(Vec::new())
        }
    }
}

/// Remove an existing file if present, ignoring `NotFound`.
fn remove_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("Failed to remove stale file: {}", path.display())),
    }
}

/// Print one reconciliation warning to stderr in yellow.
fn print_reconciliation_warning(warning: &ReconciliationWarning) {
    match warning {
        ReconciliationWarning::TotalMismatch {
            source_path,
            declared_cents,
            parsed_cents,
            difference_cents,
            ..
        } => {
            cli_tools_common::print_yellow!(
                "Warning: {source_path} declared {}€ vs parsed {}€ (diff {}€)",
                format_cents_finnish(*declared_cents),
                format_cents_finnish(*parsed_cents),
                format_cents_finnish(*difference_cents),
            );
        }
        ReconciliationWarning::DuplicateStatement {
            source_path,
            existing_path,
            ..
        } => {
            cli_tools_common::print_yellow!("Warning: duplicate statement {source_path} matches {existing_path}");
        }
        ReconciliationWarning::MissingMonths { missing, .. } => {
            let formatted: Vec<String> = missing.iter().map(ToString::to_string).collect();
            cli_tools_common::print_yellow!("Warning: missing statement months: {}", formatted.join(", "));
        }
    }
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
        assert!(!defaults.html);
        assert!(!defaults.no_db);
        assert!(!defaults.no_charts);
        assert!(!defaults.verbose);

        let combined = VisaParseArgs::try_parse_from([
            "visaparse",
            "statements",
            "-o",
            "out.csv",
            "-p",
            "-n",
            "12",
            "-H",
            "-D",
            "-G",
            "-v",
        ])
        .expect("combined arguments should parse");
        assert_eq!(combined.path, Some(PathBuf::from("statements")));
        assert_eq!(combined.output.as_deref(), Some("out.csv"));
        assert!(combined.print);
        assert_eq!(combined.number, Some(12));
        assert!(combined.html);
        assert!(combined.no_db);
        assert!(combined.no_charts);
        assert!(combined.verbose);
    }

    #[test]
    fn parses_subcommands_and_verifies_short_and_long_flags() {
        let import_args =
            VisaParseArgs::try_parse_from(["visaparse", "import", "statements", "-r"]).expect("import should parse");
        assert!(matches!(
            import_args.command,
            Some(VisaParseCommand::Import(ImportArgs { reparse: true, .. }))
        ));

        let report_args = VisaParseArgs::try_parse_from([
            "visaparse",
            "report",
            "-y",
            "2024",
            "-y",
            "2025",
            "-H",
            "-x",
            "-c",
            "-C",
            "Groceries",
            "-m",
            "K-MARKET",
            "-o",
            "out",
        ])
        .expect("report should parse");
        assert!(matches!(
            report_args.command,
            Some(VisaParseCommand::Report(ReportArgs {
                html: true,
                excel: true,
                csv: true,
                ..
            }))
        ));

        let stats_args =
            VisaParseArgs::try_parse_from(["visaparse", "stats", "-a", "-j", "-G"]).expect("stats should parse");
        assert!(matches!(
            stats_args.command,
            Some(VisaParseCommand::Stats(StatsArgs {
                json: true,
                no_charts: true,
                ..
            }))
        ));

        let status_args =
            VisaParseArgs::try_parse_from(["visaparse", "status", "-P", "-j"]).expect("status should parse");
        assert!(matches!(
            status_args.command,
            Some(VisaParseCommand::Status(StatusArgs {
                prune_missing: true,
                json: true,
                ..
            }))
        ));

        let completion = VisaParseArgs::try_parse_from(["visaparse", "completion", "bash", "--install"])
            .expect("completion should parse");
        assert!(matches!(
            completion.command,
            Some(VisaParseCommand::Completion(CompletionArgs {
                shell: Shell::Bash,
                install: true
            }))
        ));

        VisaParseArgs::command().debug_assert();
    }
}
