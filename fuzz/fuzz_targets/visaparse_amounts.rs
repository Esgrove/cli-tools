//! Fuzz signed currency amount extraction, integer-cent parsing, and formatting round trips.
//!
//! Ensures `parse_sum_cents`, `extract_trailing_signed_amount`, and `extract_items` never panic,
//! agree on sign and thousands grouping across all supported space variants,
//! and round-trip formatted cent values cleanly.

#![no_main]

use cli_tools_visaparse::parse::extract_items;
use cli_tools_visaparse::{
    ProcessingRules, StatementMonth, extract_trailing_signed_amount, format_cents_dot, format_cents_finnish,
    format_cents_grouped_euro, parse_sum_cents,
};
use libfuzzer_sys::fuzz_target;

/// Maximum fuzz input byte length processed per iteration to keep regex matching bounded.
const MAX_INPUT_BYTES: usize = 2048;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT_BYTES {
        return;
    }

    let text = String::from_utf8_lossy(data);

    // 1. Direct integer-cent parsing and formatting round trips.
    if let Ok(cents) = parse_sum_cents(&text) {
        let finnish = format_cents_finnish(cents);
        let dot = format_cents_dot(cents);
        assert_eq!(
            parse_sum_cents(&finnish).ok(),
            Some(cents),
            "finnish round trip: {text:?}"
        );
        assert_eq!(parse_sum_cents(&dot).ok(), Some(cents), "dot round trip: {text:?}");

        let grouped = format_cents_grouped_euro(cents);
        if let Some(without_currency) = grouped.strip_suffix('€') {
            assert_eq!(
                parse_sum_cents(without_currency).ok(),
                Some(cents),
                "grouped round trip: {text:?}"
            );

            // Unicode minus and alternate thousands group spaces must parse identically.
            for space in ['\u{00a0}', '\u{202f}', '\u{2009}', '\u{2007}'] {
                let variant = without_currency.replace(' ', &space.to_string());
                let unicode_signed = if cents < 0 {
                    variant.replacen('-', "\u{2212}", 1)
                } else {
                    variant
                };
                assert_eq!(
                    parse_sum_cents(&unicode_signed).ok(),
                    Some(cents),
                    "space/sign variant round trip: {unicode_signed:?}"
                );

                // Trailing amount extractor must recover the exact signed amount when placed on a row.
                let row = format!("Hyvitys MERCHANT  {unicode_signed}");
                let extracted = extract_trailing_signed_amount(&row);
                assert_eq!(
                    extracted,
                    Some(("Hyvitys MERCHANT", unicode_signed.as_str())),
                    "row extraction: {row:?}"
                );
            }
        }
    }

    // 2. Arbitrary trailing amount extraction must never panic and must agree with parse_sum_cents.
    if let Some((before, amount)) = extract_trailing_signed_amount(&text) {
        let parsed = parse_sum_cents(amount);
        if let Ok(expected_cents) = parsed
            && !before.contains('\n')
            && !before.contains('\r')
        {
            let synthetic_row = if before.is_empty() {
                format!("05.02. Osto MERCHANT  {amount}")
            } else {
                format!("05.02. {before}  {amount}")
            };
            let rules = ProcessingRules::default();
            let month = StatementMonth { year: 2024, month: 2 };
            if let Ok(items) = extract_items(&[synthetic_row], month, &rules)
                && let Some(first) = items.first()
            {
                assert_eq!(
                    first.sum_cents, expected_cents,
                    "extracted row sign/value mismatch: {text:?}"
                );
            }
        }
    }

    // 3. Direct row extraction on arbitrary text must never panic.
    let raw_row = format!("05.02. {text}");
    let rules = ProcessingRules::default();
    let _ = extract_items(&[raw_row], StatementMonth { year: 2024, month: 2 }, &rules);
});
