//! Merchant name normalization, DJ sheet filtering, and spending category classification rules.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;

use crate::types::UNCATEGORIZED;

static RE_BRACKETS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\[\({\]}\)]+").expect("Failed to create regex pattern for brackets"));

static RE_WHITESPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s{2,}").expect("Failed to create regex pattern for whitespace"));

/// Built-in substring replacement pairs applied during merchant name normalization.
pub static REPLACE_PAIRS: [(&str, &str); 11] = [
    ("4029357733", ""),
    (" - ", " "),
    (" . ", " "),
    (", ", " "),
    (" 35314369001", ""),
    (" 402-935-7733", ""),
    (" DRI ", " "),
    (" LEVISTRAUSS ", " LEVIS "),
    (".COMFI", ".COM"),
    ("CHATGPT SUBSCRIPTION HTTPSOPENAI.C", "CHATGPT SUBSCRIPTION OPENAI.COM"),
    ("VFI ", ""),
];

/// Built-in prefix replacements applied during merchant name normalization.
pub static REPLACE_START_PAIRS: [(&str, &str); 4] = [("CHF ", ""), ("CHF", ""), ("WWW.", ""), ("MOB.PAY", "MOBILEPAY")];

/// Built-in whole-name replacements triggered when a merchant name contains a pattern.
pub static REPLACE_CONTAINS: [(&str, &str); 7] = [
    ("EPASSI", "EPASSI"),
    ("FINNAIR", "FINNAIR"),
    ("IDA RADIO RY", "IDA RADIO RY"),
    ("ITUNES.COM", "APPLE ITUNES"),
    ("K-CITYMARKET", "K-MARKET"),
    ("VERKKOKAUPPA.COM", "VERKKOKAUPPA.COM"),
    ("WOLT", "WOLT"),
];

/// Built-in prefixes that collapse the entire merchant name to the matching prefix.
pub static REPLACE_START: [&str; 11] = [
    "ALEPA",
    "BEAMHILL",
    "HERTZ",
    "K-MARKET",
    "PAYPAL BANDCAMP",
    "PAYPAL BEATPORT",
    "PAYPAL DJCITY",
    "PAYPAL DROPBOX",
    "PAYPAL MISTERB",
    "PAYPAL PATREON",
    "STOCKMANN",
];

/// Non-DJ items left out of the DJ sheet unless the user config sets its own list.
pub static DEFAULT_FILTER_PREFIXES: [&str; 82] = [
    "1BAR",
    "45 SPECIAL",
    "ALEPA",
    "ALKO",
    "ALLAS SEA POOL",
    "AVECRA",
    "BAMILAMI",
    "BAR ",
    "BASTARD BURGERS",
    "CHATGPT SUBSCRIPTION",
    "CLAS OHLSON",
    "CLASSIC TROIJA",
    "COCKTAIL TRADING COMPA",
    "CRAFT BEER HELSINKI",
    "DICK JOHNSON",
    "DIF DONER",
    "EPASSI",
    "EVENTUAL",
    "F1.COM",
    "FAZER RAVINTOLAT",
    "FINNAIR",
    "FINNKINO",
    "FISKARS FINLAND",
    "FLOW FESTIVAL ",
    "HANKI BAARI",
    "HENRY'S PUB",
    "HESBURGER",
    "HOTEL ",
    "IPA GROUP",
    "K-MARKET",
    "K-RAUTA",
    "KAIKU HELSINKI",
    "KAMPIN ",
    "KELTAINEN RUUSU",
    "KULTTUURITALO",
    "KULUTTAJA.FI",
    "KUUDESLINJA",
    "LA TORREFAZIONE",
    "LAMINA SKATE SH",
    "LEVIN ALPPITALOT",
    "LOPEZ KALLIO",
    "LUNDIA",
    "MAKIA CLOTHING",
    "MCD ",
    "MCDONALD",
    "MESTARITALLI",
    "MOBILEPAY HELSINGIN SEUDUN",
    "MONOMESTA",
    "MUJI",
    "PAYPAL BJORNBORG",
    "PAYPAL EPIC GAMES",
    "PAYPAL LEVISTRAUSS",
    "PAYPAL MCOMPANY",
    "PAYPAL MISTERB",
    "PAYPAL NIKE",
    "PAYPAL STEAM GAMES",
    "PISTE SKI LODGE",
    "PISTEVUOKRAAMO RUKATUNTURI",
    "PIZZALA",
    "RAGS FASHION",
    "RAVINTOLA",
    "RAVINTOTALOT OY",
    "RIIPINEN RESTAURANTS",
    "RIIPISEN RIISTA",
    "RIVIERA",
    "RUKAHUOLTO",
    "RUKAN CAMP",
    "RUKASTORE",
    "S-MARKET",
    "SEISKATUUMA",
    "SMARTUM",
    "SOOSIKAUPPA",
    "SOUP&MORE",
    "SP TOPPED",
    "STADIUM",
    "STOCKMANN",
    "TEERENPELI",
    "THE SOCIAL BURGER JOINT",
    "TIKETTI.FI",
    "TORTILLA HOUSE",
    "TUNTUR.MAX OY SKI BISTRO",
    "WOLT",
];

/// Built-in spending category definitions matched in priority order against normalized merchant names.
pub static DEFAULT_CATEGORY_RULES: &[(&str, &[&str])] = &[
    (
        "Groceries",
        &["K-MARKET", "ALEPA", "S-MARKET", "PRISMA", "LIDL", "ALKO", "STOCKMANN"],
    ),
    (
        "Dining & Delivery",
        &[
            "WOLT",
            "FOODORA",
            "HESBURGER",
            "MCD ",
            "MCDONALD",
            "BASTARD BURGERS",
            "THE SOCIAL BURGER JOINT",
            "RAVINTOLA",
            "BAR ",
            "1BAR",
            "HENRY'S PUB",
            "TEERENPELI",
            "CRAFT BEER",
            "FAZER RAVINTOLAT",
            "LA TORREFAZIONE",
            "SOUP&MORE",
            "TORTILLA HOUSE",
            "PIZZALA",
            "DIF DONER",
            "LOPEZ KALLIO",
            "RIVIERA",
            "HANKI BAARI",
            "COCKTAIL TRADING",
            "RIIPINEN",
            "RIIPISEN",
            "SKI BISTRO",
            "MESTARITALLI",
            "KAMPIN ",
            "CAFE",
            "KAHVILA",
            "RESTAURANT",
        ],
    ),
    (
        "Music & DJ",
        &[
            "PAYPAL BANDCAMP",
            "PAYPAL BEATPORT",
            "PAYPAL DJCITY",
            "BANDCAMP",
            "BEATPORT",
            "DJCITY",
            "THOMANN",
            "IDA RADIO",
        ],
    ),
    (
        "Subscriptions & Digital",
        &[
            "SPOTIFY",
            "APPLE ITUNES",
            "APPLE.COM",
            "CHATGPT",
            "OPENAI",
            "PAYPAL DROPBOX",
            "PAYPAL PATREON",
            "NETFLIX",
            "YOUTUBE",
            "GITHUB",
            "CLOUDFLARE",
            "ICLOUD",
            "GOOGLE",
        ],
    ),
    (
        "Travel & Transport",
        &[
            "FINNAIR",
            "VR ",
            "HSL",
            "MOBILEPAY HELSINGIN SEUDUN",
            "UBER",
            "BOLT",
            "HERTZ",
            "HOTEL ",
            "AIRBNB",
            "BOOKING.COM",
            "LEVIN ALPPITALOT",
            "RUKA",
            "PISTE SKI",
            "PISTEVUOKRAAMO",
        ],
    ),
    (
        "Electronics & Shopping",
        &[
            "VERKKOKAUPPA.COM",
            "CLAS OHLSON",
            "K-RAUTA",
            "LUNDIA",
            "MUJI",
            "FISKARS",
            "STADIUM",
            "BEAMHILL",
            "MAKIA",
            "RAGS FASHION",
            "PAYPAL NIKE",
            "PAYPAL BJORNBORG",
            "PAYPAL LEVISTRAUSS",
            "LAMINA SKATE",
            "AMAZON",
            "IKEA",
        ],
    ),
    (
        "Entertainment & Events",
        &[
            "FINNKINO",
            "TIKETTI.FI",
            "LIPPU.FI",
            "FLOW FESTIVAL",
            "KAIKU HELSINKI",
            "KUUDESLINJA",
            "KULTTUURITALO",
            "ALLAS SEA POOL",
            "F1.COM",
            "PAYPAL STEAM",
            "PAYPAL EPIC GAMES",
            "STEAM",
        ],
    ),
    (
        "Services & Benefits",
        &["EPASSI", "SMARTUM", "MOBILEPAY", "KULUTTAJA.FI"],
    ),
];

/// Configurable merchant name normalization rules layered on top of built-in defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NormalizationRules {
    /// Additional `[pattern, replacement]` substring replacements (uppercased).
    pub extra_replace_pairs: Vec<(String, String)>,
    /// Additional `[pattern, replacement]` whole-name contains replacements (uppercased).
    pub extra_replace_contains: Vec<(String, String)>,
    /// Additional prefixes that collapse a matching merchant name to the prefix (uppercased).
    pub extra_replace_start: Vec<String>,
}

/// Ordered category matching rules applied to normalized merchant names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryRules {
    /// Priority-ordered `(category_name, uppercase_patterns)` entries.
    entries: Vec<(String, Vec<String>)>,
}

/// Complete normalization, category, and DJ filtering ruleset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessingRules {
    /// Merchant name normalization rules.
    pub normalization: NormalizationRules,
    /// Spending category classification rules.
    pub categories: CategoryRules,
    /// Uppercase merchant prefixes left out of the DJ sheet.
    pub filter_prefixes: Vec<String>,
}

impl NormalizationRules {
    /// Build normalization rules with optional user-provided extensions converted to uppercase.
    #[must_use]
    pub fn with_extensions(
        replace_pairs: &[(String, String)],
        replace_contains: &[(String, String)],
        replace_start: &[String],
    ) -> Self {
        Self {
            extra_replace_pairs: replace_pairs
                .iter()
                .map(|(pattern, replacement)| (pattern.to_uppercase(), replacement.to_uppercase()))
                .collect(),
            extra_replace_contains: replace_contains
                .iter()
                .map(|(pattern, replacement)| (pattern.to_uppercase(), replacement.to_uppercase()))
                .collect(),
            extra_replace_start: replace_start.iter().map(|prefix| prefix.to_uppercase()).collect(),
        }
    }

    /// Normalize a raw merchant name using the built-in pipeline and any user extensions.
    #[must_use]
    pub fn normalize(&self, text: &str) -> String {
        let mut name = format_name(text);

        for (pattern, replacement) in &self.extra_replace_contains {
            if !pattern.is_empty() && name.contains(pattern.as_str()) {
                name.clone_from(replacement);
            }
        }

        for (pattern, replacement) in &self.extra_replace_pairs {
            if !pattern.is_empty() {
                name = name.replace(pattern.as_str(), replacement.as_str());
            }
        }

        for prefix in &self.extra_replace_start {
            if !prefix.is_empty() && name.starts_with(prefix.as_str()) {
                name.clone_from(prefix);
            }
        }

        RE_WHITESPACE.replace_all(&name, " ").trim().to_owned()
    }
}

impl Default for CategoryRules {
    fn default() -> Self {
        Self::with_overrides(&BTreeMap::new())
    }
}

impl CategoryRules {
    /// Build category rules combining user-defined categories (checked first) with built-in defaults.
    #[must_use]
    pub fn with_overrides(user_categories: &BTreeMap<String, Vec<String>>) -> Self {
        let mut entries: Vec<(String, Vec<String>)> = Vec::new();

        for (category, patterns) in user_categories {
            let uppercase_patterns: Vec<String> = patterns
                .iter()
                .map(|pattern| pattern.trim().to_uppercase())
                .filter(|pattern| !pattern.is_empty())
                .collect();
            if !uppercase_patterns.is_empty() {
                entries.push((category.clone(), uppercase_patterns));
            }
        }

        for (default_category, default_patterns) in DEFAULT_CATEGORY_RULES {
            if user_categories
                .keys()
                .any(|category| category.eq_ignore_ascii_case(default_category))
            {
                continue;
            }
            entries.push((
                (*default_category).to_owned(),
                default_patterns.iter().map(|pattern| (*pattern).to_owned()).collect(),
            ));
        }

        Self { entries }
    }

    /// Classify a normalized merchant name into a category label, falling back to [`UNCATEGORIZED`].
    #[must_use]
    pub fn classify(&self, normalized_name: &str) -> String {
        let upper = normalized_name.to_uppercase();
        for (category, patterns) in &self.entries {
            if patterns.iter().any(|pattern| upper.contains(pattern.as_str())) {
                return category.clone();
            }
        }
        UNCATEGORIZED.to_owned()
    }
}

impl Default for ProcessingRules {
    fn default() -> Self {
        Self {
            normalization: NormalizationRules::default(),
            categories: CategoryRules::default(),
            filter_prefixes: DEFAULT_FILTER_PREFIXES.iter().map(ToString::to_string).collect(),
        }
    }
}

impl ProcessingRules {
    /// Return whether a normalized merchant name belongs on the DJ sheet.
    #[must_use]
    pub fn is_dj_item(&self, normalized_name: &str) -> bool {
        !self
            .filter_prefixes
            .iter()
            .any(|prefix| normalized_name.starts_with(prefix.as_str()))
    }
}

/// Normalize a raw merchant name using the built-in transformation rules.
#[must_use]
pub fn format_name(text: &str) -> String {
    let trimmed = text.trim();
    let without_osto = trimmed
        .strip_prefix("Osto ")
        .or_else(|| trimmed.strip_prefix("OSTO "))
        .unwrap_or(trimmed);
    let mut name = without_osto.replace("TC*", "").replace(['*', '/', '_'], " ");

    name = RE_BRACKETS.replace_all(&name, "").to_string();
    name = RE_WHITESPACE.replace_all(&name, " ").trim().to_string();
    name = name.to_uppercase();

    for (pattern, replacement) in &REPLACE_CONTAINS {
        if name.contains(pattern) {
            name = (*replacement).to_string();
        }
    }

    for (pattern, replacement) in &REPLACE_PAIRS {
        name = name.replace(pattern, replacement);
    }

    for (pattern, replacement) in &REPLACE_START_PAIRS {
        if name.starts_with(pattern) {
            name = name.replacen(pattern, replacement, 1);
        }
    }

    for prefix in &REPLACE_START {
        if name.starts_with(prefix) {
            name = (*prefix).to_string();
        }
    }

    RE_WHITESPACE.replace_all(&name, " ").trim().to_string()
}

#[cfg(test)]
mod test_format_name {
    use super::*;

    #[test]
    fn normalizes_prefixes_punctuation_and_known_merchants() {
        assert_eq!(format_name("Osto K-MARKET HELSINKI"), "K-MARKET");
        assert_eq!(format_name("TC*VERKKOKAUPPA.COM"), "VERKKOKAUPPA.COM");
        assert_eq!(format_name("PAYPAL*BANDCAMP"), "PAYPAL BANDCAMP");
        assert_eq!(format_name("APPLE/ITUNES"), "APPLE ITUNES");
        assert_eq!(format_name("SOME_STORE_NAME"), "SOME STORE NAME");
        assert_eq!(
            format_name("STORE (LOCATION) [CODE] {INFO}"),
            "STORE LOCATION CODE INFO"
        );
        assert_eq!(format_name("lowercase store"), "LOWERCASE STORE");
        assert_eq!(format_name("  STORE    NAME  "), "STORE NAME");
        assert_eq!(format_name("PAYPAL 4029357733"), "PAYPAL");
        assert_eq!(format_name("STEAM 35314369001"), "STEAM");
        assert_eq!(format_name("STORE DRI NAME"), "STORE NAME");
        assert_eq!(format_name("VFI STORE NAME"), "STORE NAME");
        assert_eq!(format_name("PTL*EPASSI ESPOO"), "EPASSI");
        assert_eq!(format_name("FINNAIR PLUS SHOP"), "FINNAIR");
        assert_eq!(format_name("APPLE.COM/BILL ITUNES.COM"), "APPLE ITUNES");
        assert_eq!(format_name("K-CITYMARKET KAMPPI"), "K-MARKET");
        assert_eq!(format_name("TC*VERKKOKAUPPA.COM OY"), "VERKKOKAUPPA.COM");
        assert_eq!(format_name("WOLT OY FINLAND"), "WOLT");
        assert_eq!(format_name("WWW.EXAMPLE.COM"), "EXAMPLE.COM");
        assert_eq!(format_name("MOB.PAY STORE"), "MOBILEPAY STORE");
        assert_eq!(format_name("CHF STORE"), "STORE");
        assert_eq!(format_name("ALEPA KAMPPI HELSINKI"), "ALEPA");
        assert_eq!(format_name("STOCKMANN HELSINKI CENTER"), "STOCKMANN");
        assert_eq!(format_name("PAYPAL BANDCAMP SAN FRANCISCO"), "PAYPAL BANDCAMP");
        assert_eq!(format_name("PAYPAL BEATPORT BERLIN"), "PAYPAL BEATPORT");
        assert_eq!(format_name("PAYPAL DJCITY USA"), "PAYPAL DJCITY");
        assert_eq!(format_name("PAYPAL DROPBOX PREMIUM"), "PAYPAL DROPBOX");
        assert_eq!(format_name("PAYPAL PATREON MEMBERSH"), "PAYPAL PATREON");
        assert_eq!(format_name("HERTZ RENTAL CAR HELSINKI"), "HERTZ");
        assert_eq!(format_name("BEAMHILL OY HELSINKI"), "BEAMHILL");
        assert_eq!(
            format_name("CHATGPT SUBSCRIPTION HTTPSOPENAI.C"),
            "CHATGPT SUBSCRIPTION OPENAI.COM"
        );
        assert_eq!(format_name("STORE LEVISTRAUSS JEANS"), "STORE LEVIS JEANS");
        assert_eq!(format_name("STORE.COMFI"), "STORE.COM");
    }

    #[test]
    fn custom_normalization_rules_extend_defaults() {
        let rules = NormalizationRules::with_extensions(
            &[("HELSINKI".to_string(), String::new())],
            &[("LOCAL COFFEE".to_string(), "COFFEE SHOP".to_string())],
            &["CUSTOM CHAIN".to_string()],
        );
        assert_eq!(rules.normalize("Osto Local Coffee Roastery"), "COFFEE SHOP");
        assert_eq!(rules.normalize("Osto Custom Chain Center"), "CUSTOM CHAIN");
        assert_eq!(rules.normalize("Osto Bakery Helsinki"), "BAKERY");
    }
}

#[cfg(test)]
mod test_category_rules {
    use super::*;

    #[test]
    fn classifies_default_and_overridden_categories() {
        let defaults = CategoryRules::default();
        assert_eq!(defaults.classify("K-MARKET"), "Groceries");
        assert_eq!(defaults.classify("WOLT"), "Dining & Delivery");
        assert_eq!(defaults.classify("PAYPAL BANDCAMP"), "Music & DJ");
        assert_eq!(defaults.classify("SPOTIFY AB"), "Subscriptions & Digital");
        assert_eq!(defaults.classify("FINNAIR"), "Travel & Transport");
        assert_eq!(defaults.classify("VERKKOKAUPPA.COM"), "Electronics & Shopping");
        assert_eq!(defaults.classify("FINNKINO"), "Entertainment & Events");
        assert_eq!(defaults.classify("EPASSI"), "Services & Benefits");
        assert_eq!(defaults.classify("UNKNOWN MERCHANT"), UNCATEGORIZED);

        let mut custom = BTreeMap::new();
        custom.insert("Studio".to_string(), vec!["EXAMPLE.COM".to_string()]);
        let rules = CategoryRules::with_overrides(&custom);
        assert_eq!(rules.classify("EXAMPLE.COM"), "Studio");
        assert_eq!(rules.classify("K-MARKET"), "Groceries");
    }
}
