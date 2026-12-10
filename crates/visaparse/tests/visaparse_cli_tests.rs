//! End to end CLI tests for the `visaparse` binary.
//!
//! Each run sets isolated `CLI_TOOLS_CONFIG` and `CLI_TOOLS_DB` paths under a temporary directory
//! so tests never touch user configuration or the user's `cli-tools.redb`.

use std::path::Path;
use std::process::{Command, Output};

use cli_tools_common::test_support::TempTree;

/// Build a `visaparse` command isolated to `tree` for config and database state.
fn run_visaparse(tree: &TempTree, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_visaparse"))
        .args(args)
        .current_dir(tree.path())
        .env_remove("CARGO_MANIFEST_DIR")
        .env("HOME", tree.path())
        // Skip the user config, since Windows resolves the home directory without HOME.
        .env("CLI_TOOLS_CONFIG", "")
        // Isolate cli-tools.redb so tests never touch the user's database.
        .env("CLI_TOOLS_DB", tree.join("home/cli-tools.redb"))
        .env("USERPROFILE", tree.path())
        .env("NO_COLOR", "1")
        .output()
        .expect("visaparse binary should run")
}

/// Run visaparse with a named workbook and check that the matching CSV is written beside it.
fn assert_workbook_and_sibling_csv(output_name: &str) {
    let tree = TempTree::with_entries(&["reports/"]);
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/visa_sample.xml");
    let fixture_str = fixture.to_str().expect("UTF-8 fixture path");
    let output = run_visaparse(&tree, &[fixture_str, "-o", output_name]);

    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let csv = tree.read("reports/report.csv");
    assert!(csv.starts_with("Date,Name,Sum\n"));
    assert!(csv.contains("2024.02.05,K-MARKET,25.50\n"));
    assert!(
        std::fs::read(tree.join(output_name))
            .expect("workbook should exist")
            .starts_with(b"PK\x03\x04")
    );
}

#[test]
fn named_workbook_writes_the_csv_beside_it() {
    assert_workbook_and_sibling_csv("reports/report.xlsx");
}

#[test]
fn uppercase_workbook_extension_preserves_the_requested_filename() {
    assert_workbook_and_sibling_csv("reports/report.XLSX");
}

#[test]
fn default_mode_with_html_and_no_db_writes_all_reports_without_creating_db() {
    let tree = TempTree::with_entries(&["reports/"]);
    let fixtures_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let fixtures_str = fixtures_dir.to_str().expect("UTF-8 fixture path");

    let output = run_visaparse(&tree, &[fixtures_str, "-o", "reports", "-H", "-D"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

    assert!(tree.join("reports/VISA.csv").is_file());
    assert!(tree.join("reports/VISA.xlsx").is_file());
    assert!(tree.join("reports/VISA.html").is_file());
    assert!(!tree.join("home/cli-tools.redb").exists());

    let html = tree.read("reports/VISA.html");
    assert!(html.contains("<!DOCTYPE html>"));
    assert!(html.contains("VISAPARSE"));
}

#[test]
fn import_report_stats_and_status_work_across_multiple_years_from_db() {
    let tree = TempTree::with_entries(&["reports/", "statements/"]);
    let fixtures_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let sample_xml = std::fs::read(fixtures_dir.join("visa_sample.xml")).expect("read sample fixture");
    let transition_xml = std::fs::read(fixtures_dir.join("visa_year_transition.xml")).expect("read transition fixture");
    tree.file_with("statements/2024_sample.xml", sample_xml);
    tree.file_with("statements/2025_transition.xml", transition_xml);

    // First import adds both statements.
    let first_import = run_visaparse(&tree, &["import", "statements"]);
    assert!(
        first_import.status.success(),
        "{}",
        String::from_utf8_lossy(&first_import.stderr)
    );
    let import_stdout = String::from_utf8_lossy(&first_import.stdout);
    assert!(import_stdout.contains("2 added"), "{import_stdout}");

    // Second import skips both unchanged files.
    let second_import = run_visaparse(&tree, &["import", "statements"]);
    assert!(second_import.status.success());
    let second_stdout = String::from_utf8_lossy(&second_import.stdout);
    assert!(second_stdout.contains("2 skipped"), "{second_stdout}");

    // Status --json reports both years and 14 total items.
    let status_output = run_visaparse(&tree, &["status", "-j"]);
    assert!(status_output.status.success());
    let status_json: serde_json::Value = serde_json::from_slice(&status_output.stdout).expect("valid status json");
    assert_eq!(status_json["statement_count"], 2);
    assert_eq!(status_json["item_count"], 14);
    assert_eq!(status_json["years"], serde_json::json!([2024, 2025]));

    // Stats --json for 2025 only returns only 2025 transactions.
    let year_stats_output = run_visaparse(&tree, &["stats", "-y", "2025", "-j"]);
    assert!(year_stats_output.status.success());
    let year_stats_json: serde_json::Value =
        serde_json::from_slice(&year_stats_output.stdout).expect("valid stats json");
    assert_eq!(year_stats_json["summary"]["total_count"], 3);
    assert_eq!(year_stats_json["yearly"].as_array().unwrap().len(), 1);
    assert_eq!(year_stats_json["yearly"][0]["year"], 2025);

    // Report generates multi-year HTML, Excel, and CSV directly from cli-tools.redb.
    let report_output = run_visaparse(&tree, &["report", "-a", "-H", "-x", "-c", "-o", "reports/multi"]);
    assert!(
        report_output.status.success(),
        "{}",
        String::from_utf8_lossy(&report_output.stderr)
    );
    assert!(tree.join("reports/multi/VISA.html").is_file());
    assert!(tree.join("reports/multi/VISA.xlsx").is_file());
    assert!(tree.join("reports/multi/VISA.csv").is_file());

    // Clear removes all stored data cleanly.
    let clear_output = run_visaparse(&tree, &["status", "-c"]);
    assert!(clear_output.status.success());
    let after_clear = run_visaparse(&tree, &["status", "-j"]);
    let after_json: serde_json::Value = serde_json::from_slice(&after_clear.stdout).expect("valid status json");
    assert_eq!(after_json["statement_count"], 0);
    assert_eq!(after_json["item_count"], 0);
}

#[test]
fn read_only_commands_report_pending_migration_and_migrate_command_imports_without_xml() {
    use cli_tools_db::legacy_sqlite::rusqlite::Connection;

    let tree = TempTree::with_entries(&["home/"]);
    let legacy_db = tree.join("home/cli-tools.db");
    let redb_path = tree.join("home/cli-tools.redb");

    let connection = Connection::open(&legacy_db).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE schema_migrations (component TEXT PRIMARY KEY, version INTEGER NOT NULL);
             INSERT INTO schema_migrations VALUES ('visaparse', 1);
             CREATE TABLE visa_statements (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 source_path TEXT NOT NULL UNIQUE,
                 content_hash TEXT NOT NULL UNIQUE,
                 file_size INTEGER NOT NULL,
                 modified_time INTEGER,
                 modified_time_ns INTEGER NOT NULL DEFAULT 0,
                 invoice_number TEXT,
                 period_start TEXT,
                 period_end TEXT,
                 statement_year INTEGER NOT NULL,
                 statement_month INTEGER NOT NULL,
                 declared_total_cents INTEGER,
                 parsed_total_cents INTEGER NOT NULL,
                 card_name TEXT,
                 imported_at INTEGER NOT NULL
             );
             CREATE TABLE visa_items (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 statement_id INTEGER NOT NULL,
                 row_index INTEGER NOT NULL,
                 item_date TEXT NOT NULL,
                 year INTEGER NOT NULL,
                 month INTEGER NOT NULL,
                 raw_name TEXT NOT NULL,
                 normalized_name TEXT NOT NULL,
                 sum_cents INTEGER NOT NULL
             );
             INSERT INTO visa_statements (
                 id, source_path, content_hash, file_size, modified_time, modified_time_ns,
                 invoice_number, period_start, period_end, statement_year, statement_month,
                 declared_total_cents, parsed_total_cents, card_name, imported_at
             ) VALUES (
                 1, '/statements/2024_02.xml', 'abc123', 100, 1700000000, 0,
                 'INV-1', '2024-02-01', '2024-02-29', 2024, 2,
                 2550, 2550, 'Gold', 1700000000
             );
             INSERT INTO visa_items (
                 statement_id, row_index, item_date, year, month, raw_name, normalized_name, sum_cents
             ) VALUES (
                 1, 0, '2024-02-05', 2024, 2, 'K-MARKET', 'K-MARKET', 2550
             );",
        )
        .unwrap();
    drop(connection);

    for args in [&["status"][..], &["status", "-j"], &["stats"], &["report", "-p"]] {
        let output = run_visaparse(&tree, args);
        assert!(
            !output.status.success(),
            "visaparse {args:?} should report pending migration instead of empty database"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("visaparse migrate"),
            "expected actionable migration message for {args:?}, got: {stderr}"
        );
        assert!(
            !redb_path.exists(),
            "read-only visaparse {args:?} must not create cli-tools.redb"
        );
    }

    let migrate_output = run_visaparse(&tree, &["migrate"]);
    assert!(
        migrate_output.status.success(),
        "visaparse migrate failed: {}",
        String::from_utf8_lossy(&migrate_output.stderr)
    );
    assert!(redb_path.is_file());

    let status_after = run_visaparse(&tree, &["status", "-j"]);
    assert!(status_after.status.success(), "{status_after:?}");
    let status_json: serde_json::Value = serde_json::from_slice(&status_after.stdout).expect("valid json");
    assert_eq!(status_json["statement_count"], 1);
    assert_eq!(status_json["item_count"], 1);

    let summary_after = run_visaparse(&tree, &["stats"]);
    assert!(
        summary_after.status.success(),
        "visaparse stats after migrate failed: {}",
        String::from_utf8_lossy(&summary_after.stderr)
    );
}

#[test]
fn print_only_mode_never_creates_outputs_or_database_and_leaves_existing_db_unchanged() {
    let tree = TempTree::with_entries(&["reports/", "statements/"]);
    let fixtures_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let sample_path = fixtures_dir.join("visa_sample.xml");
    let transition_path = fixtures_dir.join("visa_year_transition.xml");
    let db_path = tree.join("home/cli-tools.redb");

    // 1. With no existing database, `--print` must not create cli-tools.redb or report files.
    let print_fresh = run_visaparse(
        &tree,
        &[
            sample_path.to_str().expect("utf8 path"),
            "-p",
            "-H",
            "-o",
            "reports/out",
        ],
    );
    assert!(
        print_fresh.status.success(),
        "{}",
        String::from_utf8_lossy(&print_fresh.stderr)
    );
    assert!(!db_path.exists(), "--print must not create cli-tools.redb");
    assert!(!tree.join("reports/out/VISA.csv").exists());
    assert!(!tree.join("reports/out/VISA.xlsx").exists());
    assert!(!tree.join("reports/out/VISA.html").exists());

    // 2. Seed an existing database with one statement, then run `--print` on a different XML.
    let import_output = run_visaparse(&tree, &["import", transition_path.to_str().expect("utf8 path")]);
    assert!(import_output.status.success());
    let before_status = run_visaparse(&tree, &["status", "-j"]);
    let before_json: serde_json::Value = serde_json::from_slice(&before_status.stdout).expect("valid json");
    assert_eq!(before_json["statement_count"], 1);
    assert_eq!(before_json["item_count"], 6);

    let print_with_existing = run_visaparse(&tree, &[sample_path.to_str().expect("utf8 path"), "-p"]);
    assert!(print_with_existing.status.success());

    let after_status = run_visaparse(&tree, &["status", "-j"]);
    let after_json: serde_json::Value = serde_json::from_slice(&after_status.stdout).expect("valid json");
    assert_eq!(after_json["statement_count"], before_json["statement_count"]);
    assert_eq!(after_json["item_count"], before_json["item_count"]);
    assert_eq!(after_json["net_total_cents"], before_json["net_total_cents"]);
}

#[test]
fn duplicate_sample_copies_produce_8_rows_and_261_83_eur_in_both_direct_and_db_modes() {
    let tree = TempTree::with_entries(&["reports/", "statements/"]);
    let sample_bytes =
        std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/visa_sample.xml")).unwrap();
    tree.file_with("statements/copy_one.xml", &sample_bytes);
    tree.file_with("statements/copy_two.xml", &sample_bytes);

    // Direct report export (CSV + Excel + HTML) must deduplicate the two copies.
    let direct_export = run_visaparse(&tree, &["statements", "-o", "reports", "-H", "-D"]);
    assert!(
        direct_export.status.success(),
        "{}",
        String::from_utf8_lossy(&direct_export.stderr)
    );
    let csv = tree.read("reports/VISA.csv");
    assert_eq!(
        csv.lines().count(),
        9,
        "expected header + 8 deduplicated rows, got:\n{csv}"
    );

    // Direct stats --json must match DB stats --json: 8 rows, 26183 cents (€261.83), 1 statement.
    let direct_stats = run_visaparse(&tree, &["stats", "statements", "-j"]);
    assert!(direct_stats.status.success());
    let direct_json: serde_json::Value = serde_json::from_slice(&direct_stats.stdout).expect("valid direct json");
    assert_eq!(direct_json["summary"]["total_count"], 8);
    assert_eq!(direct_json["summary"]["net_total_cents"], 26_183);
    assert_eq!(direct_json["reconciliation"]["statement_count"], 1);
    assert_eq!(
        direct_json["reconciliation"]["warnings"]
            .as_array()
            .expect("warnings array")
            .len(),
        1
    );

    // Import into DB and query stats --json for parity.
    let import_output = run_visaparse(&tree, &["import", "statements"]);
    assert!(import_output.status.success());
    let db_stats = run_visaparse(&tree, &["stats", "-a", "-j"]);
    assert!(db_stats.status.success());
    let db_json: serde_json::Value = serde_json::from_slice(&db_stats.stdout).expect("valid db json");
    assert_eq!(db_json["summary"]["total_count"], 8);
    assert_eq!(db_json["summary"]["net_total_cents"], 26_183);
    assert_eq!(db_json["reconciliation"]["statement_count"], 1);
}

#[test]
fn filtered_statement_counts_match_contributing_statements_and_reconcile_full_totals_with_direct_db_parity() {
    let tree = TempTree::with_entries(&["statements/", "single/"]);
    let fixtures_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let sample_bytes = std::fs::read(fixtures_dir.join("visa_sample.xml")).unwrap();
    let transition_bytes = std::fs::read(fixtures_dir.join("visa_year_transition.xml")).unwrap();

    tree.file_with("single/2025_jan.xml", &transition_bytes);
    tree.file_with("statements/2024_feb.xml", &sample_bytes);
    tree.file_with("statements/2025_jan.xml", &transition_bytes);
    tree.file_with("statements/2025_jan_dup.xml", &transition_bytes);

    // 1. January fixture filtered to December 2024: 3 purchases, 5,735 cents, 1 source statement,
    //    reconciled once against its full unfiltered total (matched=1, mismatched=0).
    let import_single = run_visaparse(&tree, &["import", "single"]);
    assert!(import_single.status.success());

    let direct_dec = run_visaparse(&tree, &["stats", "single", "-f", "2024-12", "-t", "2024-12", "-j"]);
    assert!(
        direct_dec.status.success(),
        "{}",
        String::from_utf8_lossy(&direct_dec.stderr)
    );
    let db_dec = run_visaparse(&tree, &["stats", "-f", "2024-12", "-t", "2024-12", "-j"]);
    assert!(db_dec.status.success(), "{}", String::from_utf8_lossy(&db_dec.stderr));

    let direct_dec_json: serde_json::Value = serde_json::from_slice(&direct_dec.stdout).expect("valid direct json");
    let db_dec_json: serde_json::Value = serde_json::from_slice(&db_dec.stdout).expect("valid db json");
    assert_eq!(direct_dec_json, db_dec_json, "direct and DB JSON must match exactly");
    assert_eq!(direct_dec_json["summary"]["purchase_count"], 3);
    assert_eq!(direct_dec_json["summary"]["gross_purchases_cents"], 5_735);
    assert_eq!(direct_dec_json["summary"]["net_total_cents"], 5_735);
    assert_eq!(direct_dec_json["summary"]["statement_count"], 1);
    assert_eq!(direct_dec_json["reconciliation"]["statement_count"], 1);
    assert_eq!(direct_dec_json["reconciliation"]["matched_statements"], 1);
    assert_eq!(direct_dec_json["reconciliation"]["mismatched_statements"], 0);
    assert_eq!(direct_dec_json["reconciliation"]["warnings"], serde_json::json!([]));

    // 2. Now import the multi-statement + duplicate directory into a fresh DB.
    let clear = run_visaparse(&tree, &["status", "-c"]);
    assert!(clear.status.success());
    let import_all = run_visaparse(&tree, &["import", "statements"]);
    assert!(import_all.status.success());

    // No matches -> 0 items and 0 contributing statements in both modes.
    let direct_none = run_visaparse(&tree, &["stats", "statements", "-m", "NONEXISTENT_MERCHANT", "-j"]);
    let db_none = run_visaparse(&tree, &["stats", "-m", "NONEXISTENT_MERCHANT", "-j"]);
    let direct_none_json: serde_json::Value = serde_json::from_slice(&direct_none.stdout).expect("valid json");
    let db_none_json: serde_json::Value = serde_json::from_slice(&db_none.stdout).expect("valid json");
    assert_eq!(direct_none_json["summary"]["total_count"], 0);
    assert_eq!(direct_none_json["reconciliation"]["statement_count"], 0);
    assert_eq!(db_none_json["summary"]["total_count"], 0);
    assert_eq!(db_none_json["reconciliation"]["statement_count"], 0);

    // Year 2024 spans BOTH statements (Feb 2024 sample + Dec 2024 rows inside Jan 2025 statement)
    // and deduplicates the duplicate copy of Jan 2025 -> exactly 2 contributing statements.
    let direct_2024 = run_visaparse(&tree, &["stats", "statements", "-y", "2024", "-j"]);
    let db_2024 = run_visaparse(&tree, &["stats", "-y", "2024", "-j"]);
    let direct_2024_json: serde_json::Value = serde_json::from_slice(&direct_2024.stdout).expect("valid json");
    let db_2024_json: serde_json::Value = serde_json::from_slice(&db_2024.stdout).expect("valid json");
    assert_eq!(direct_2024_json["reconciliation"]["statement_count"], 2);
    assert_eq!(direct_2024_json["reconciliation"]["matched_statements"], 2);
    assert_eq!(direct_2024_json["reconciliation"]["mismatched_statements"], 0);
    assert_eq!(db_2024_json["reconciliation"]["statement_count"], 2);
    assert_eq!(db_2024_json["reconciliation"]["matched_statements"], 2);
    assert_eq!(db_2024_json["reconciliation"]["mismatched_statements"], 0);
    assert_eq!(direct_2024_json["summary"], db_2024_json["summary"]);

    // Merchant filter matching only one statement selects only 1 contributing statement,
    // while a merchant in both statements selects 2.
    let db_single_merchant = run_visaparse(&tree, &["stats", "-m", "EXAMPLE", "-j"]);
    assert!(db_single_merchant.status.success());
    let db_single_merchant_json: serde_json::Value =
        serde_json::from_slice(&db_single_merchant.stdout).expect("valid json");
    assert_eq!(db_single_merchant_json["reconciliation"]["statement_count"], 1);
    assert_eq!(db_single_merchant_json["reconciliation"]["matched_statements"], 1);
    assert_eq!(db_single_merchant_json["reconciliation"]["mismatched_statements"], 0);

    let db_both_merchant = run_visaparse(&tree, &["stats", "-m", "SPOTIFY", "-j"]);
    assert!(db_both_merchant.status.success());
    let db_both_merchant_json: serde_json::Value =
        serde_json::from_slice(&db_both_merchant.stdout).expect("valid json");
    assert_eq!(db_both_merchant_json["reconciliation"]["statement_count"], 2);
    assert_eq!(db_both_merchant_json["reconciliation"]["matched_statements"], 2);
    assert_eq!(db_both_merchant_json["reconciliation"]["mismatched_statements"], 0);

    // Category filter matching only one statement ("Other" only in visa_sample.xml) selects 1 statement.
    let db_category = run_visaparse(&tree, &["stats", "-C", "Other", "-j"]);
    assert!(db_category.status.success());
    let db_category_json: serde_json::Value = serde_json::from_slice(&db_category.stdout).expect("valid json");
    assert_eq!(db_category_json["reconciliation"]["statement_count"], 1);
    assert_eq!(db_category_json["reconciliation"]["mismatched_statements"], 0);
}
