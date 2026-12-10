//! Benchmarks for processing Finvoice statement rows and normalizing merchant names.

use std::hint::black_box;

use cli_tools_visaparse::parse::extract_items;
use cli_tools_visaparse::{ProcessingRules, StatementMonth};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

/// Merchant names spanning ordinary text, built-in replacement rules, and Unicode.
const MERCHANTS: [&str; 8] = [
    "TC*VERKKOKAUPPA.COM OY HELSINKI",
    "K-MARKET KAMPPI",
    "PAYPAL *BANDCAMP 4029357733",
    "Åland Bageri",
    "APPLE.COM/BILL ITUNES.COM",
    "SPOTIFY AB STOCKHOLM",
    "WWW.EXAMPLE.COM",
    "STORE (HELSINKI) [FI]",
];

/// Benchmark full row extraction for a monthly statement and a larger batch.
fn bench_statement_rows(criterion: &mut Criterion) {
    let rules = ProcessingRules::default();
    let statement = StatementMonth { year: 2024, month: 3 };
    let mut group = criterion.benchmark_group("visaparse/statement_rows");
    for count in [80, 8_000] {
        let rows: Vec<_> = (0..count)
            .zip(MERCHANTS.iter().cycle())
            .map(|(index, merchant)| format!("{:02}.02. Osto {merchant}     {},50", 1 + index % 28, 1 + index % 200))
            .collect();
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(BenchmarkId::from_parameter(count), &rows, |bencher, rows| {
            bencher.iter(|| extract_items(black_box(rows), statement, &rules).expect("valid generated rows"));
        });
        let unique_rows: Vec<_> = (0..count)
            .map(|index| format!("{:02}.02. Osto Merchant {index} Market     12,50", 1 + index % 28))
            .collect();
        group.bench_with_input(
            BenchmarkId::new("distinct_merchants", count),
            &unique_rows,
            |bencher, rows| {
                bencher.iter(|| extract_items(black_box(rows), statement, &rules).expect("valid generated rows"));
            },
        );
    }
    group.finish();
}

/// Measure the unchanged rule lookups independently of row extraction.
fn bench_merchant_rules(criterion: &mut Criterion) {
    let rules = ProcessingRules::default();
    criterion.bench_function("visaparse/normalize_merchants", |bencher| {
        bencher.iter(|| {
            for merchant in MERCHANTS {
                black_box(rules.normalization.normalize(black_box(merchant)));
            }
        });
    });
    criterion.bench_function("visaparse/classify_merchants", |bencher| {
        bencher.iter(|| {
            for merchant in MERCHANTS {
                black_box(rules.categories.classify(black_box(merchant)));
            }
        });
    });
}

criterion_group!(benches, bench_statement_rows, bench_merchant_rules);
criterion_main!(benches);
