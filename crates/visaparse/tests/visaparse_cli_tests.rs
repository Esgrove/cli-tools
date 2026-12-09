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
