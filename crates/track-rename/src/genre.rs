//! Genre normalization with lookup tables and regex rules.
//!
//! A formatted genre is a sort key rather than a readable name.
//! The main genre comes first, followed by the narrower style and the decade or year,
//! so sorting a library by genre groups every "House" or "Hip-Hop" track and then sorts them by style.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

use crate::formatting;

/// Main genres that lead a genre tag, in their canonical spelling.
///
/// A genre that ends in one of them starts with it instead,
/// so sorting by genre groups all tracks of a main genre and then sorts them by the narrower style.
const MAIN_GENRES: [&str; 11] = [
    "Disco", "Funk", "Hip-Hop", "House", "Jazz", "Pop", "R&B", "Rock", "Soul", "Techno", "Trance",
];

/// Established genre names that end in a main genre, which keep their order.
const KEPT_GENRE_NAMES: [&str; 2] = ["Baile Funk", "Brazilian Funk"];

/// Lowercase words that stay lowercase inside a genre.
const LOWERCASE_WORDS: [&str; 9] = ["and", "de", "del", "des", "du", "la", "le", "of", "the"];

/// Map folder names to default genre for that folder.
/// If the genre tag is empty, can apply default genre tag.
pub static GENRE_MAPPINGS: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    HashMap::from([
        ("DISCO 1", "Disco"),
        ("DISCO CLASSICS", "Disco"),
        ("DISCO EDITS 1", "Disco"),
        ("DISCO EDITS WAACKING", "Disco"),
        ("DISCO EDITS", "Disco"),
        ("DISCO ELECTRO", "Electro"),
        ("DISCO HI-NRG", "Disco Hi-NRG"),
        ("DISCO ITALO", "Disco Italo"),
        ("DISCO JAM 1", "Disco"),
        ("DISCO JAM", "Disco"),
        ("DISCO", "Disco"),
        ("DRUM&BASS CHILL", "Drum & Bass"),
        ("DRUM&BASS DARK", "Drum & Bass"),
        ("DRUM&BASS EDITS", "Drum & Bass"),
        ("DRUM&BASS POP", "Drum & Bass"),
        ("DRUM&BASS", "Drum & Bass"),
        ("DUBSTEP", "Dubstep"),
        ("ELECTRONICA CHILL", "Electronica"),
        ("ELECTRONICA", "Electronica"),
        ("FUNK 80s 1", "Funk 80s"),
        ("FUNK 80s", "Funk 80s"),
        ("FUNK BOOGIE 1", "Funk Boogie"),
        ("FUNK BOOGIE EDITS 1", "Funk Boogie"),
        ("FUNK BOOGIE EDITS", "Funk Boogie"),
        ("FUNK BOOGIE JAM", "Funk Boogie"),
        ("FUNK BOOGIE POP", "Funk Boogie"),
        ("FUNK BOOGIE", "Funk Boogie"),
        ("FUNK BREAKS 1", "Funk Breaks"),
        ("FUNK BREAKS CHILL", "Funk Breaks"),
        ("FUNK BREAKS EDITS", "Funk Breaks"),
        ("FUNK BREAKS JAM", "Funk Breaks"),
        ("FUNK BREAKS TOP ROCK 1", "Funk Breaks"),
        ("FUNK BREAKS TOP ROCK", "Funk Breaks"),
        ("FUNK BREAKS", "Funk Breaks"),
        ("FUNK CHILL 1", "Funk"),
        ("FUNK CHILL", "Funk"),
        ("FUNK CLASSICS 1", "Funk"),
        ("FUNK CLASSICS", "Funk"),
        ("FUNK EDITS 1", "Funk"),
        ("FUNK EDITS 80s", "Funk"),
        ("FUNK EDITS BATTLE", "Funk"),
        ("FUNK EDITS CHILL 1", "Funk"),
        ("FUNK EDITS CHILL", "Funk"),
        ("FUNK EDITS CLASSICS", "Funk"),
        ("FUNK EDITS JAM 1", "Funk"),
        ("FUNK EDITS JAM", "Funk"),
        ("FUNK EDITS", "Funk"),
        ("FUNK JAM 1", "Funk"),
        ("FUNK JAM CHILL", "Funk"),
        ("FUNK JAM", "Funk"),
        ("FUNK LOVE 1", "Funk"),
        ("FUNK LOVE CHILL", "Funk"),
        ("FUNK LOVE HITAAT", "Funk"),
        ("FUNK LOVE", "Funk"),
        ("FUNK MASHUP", "Funk"),
        ("FUNK PARTY 1", "Funk"),
        ("FUNK PARTY", "Funk"),
        ("FUNK SAMPLE", "Funk"),
        ("FUNK", "Funk"),
        ("FUNKY 1", "Funk"),
        ("FUNKY AFRO & LATIN", "Latin"),
        ("FUNKY BOOGIE 1", "Funk Boogie"),
        ("FUNKY BOOGIE JAM", "Funk Boogie"),
        ("FUNKY BOOGIE", "Funk Boogie"),
        ("FUNKY BREAKS BATTLE", "Funk Breaks"),
        ("FUNKY BREAKS CHILL", "Funk Breaks"),
        ("FUNKY BREAKS GHETTOFUNK", "Ghettofunk"),
        ("FUNKY BREAKS JAM 1", "Funk Breaks"),
        ("FUNKY BREAKS JAM", "Funk Breaks"),
        ("FUNKY BREAKS LATIN", "Funk Breaks"),
        ("FUNKY BREAKS PARTY", "Funk Breaks"),
        ("FUNKY BREAKS RAP JAM", "Funk Breaks"),
        ("FUNKY BREAKS RAP", "Funk Breaks"),
        ("FUNKY BREAKS REGGAE", "Funk Breaks"),
        ("FUNKY BREAKS", "Funk Breaks"),
        ("FUNKY CHILL", "Funk"),
        ("FUNKY JAM 1", "Disco Nu"),
        ("FUNKY JAM CHILL", "Disco Nu"),
        ("FUNKY JAM", "Disco Nu"),
        ("FUNKY NU DISCO", "Disco Nu"),
        ("FUNKY POP 1", "Funk"),
        ("FUNKY POP", "Funk"),
        ("FUNKY REMIX", "Funk"),
        ("FUNKY", "Funk"),
        ("HIPHOP 1", "Hip-Hop"),
        ("HIPHOP AFRO BEATS INSTRUMENTAL", "Afrobeats"),
        ("HIPHOP AFRO BEATS", "Afrobeats"),
        ("HIPHOP BATTLE 1", "Hip-Hop"),
        ("HIPHOP BATTLE 2000s", "Hip-Hop"),
        ("HIPHOP BATTLE 2010s", "Hip-Hop"),
        ("HIPHOP BATTLE 90s", "Hip-Hop 90s"),
        ("HIPHOP BATTLE BEATS", "Hip-Hop"),
        ("HIPHOP BATTLE BREAKS", "Hip-Hop"),
        ("HIPHOP BATTLE CLUB", "Hip-Hop"),
        ("HIPHOP BATTLE G-FUNK INSTRUMENTAL", "Hip-Hop"),
        ("HIPHOP BATTLE G-FUNK", "Hip-Hop"),
        ("HIPHOP BATTLE INSTRUMENTAL", "Hip-Hop"),
        ("HIPHOP BATTLE NEW", "Hip-Hop"),
        ("HIPHOP BATTLE POPPING INSTRUMENTAL", "Hip-Hop"),
        ("HIPHOP BATTLE POPPING", "Hip-Hop"),
        ("HIPHOP BATTLE SPECIAL", "Hip-Hop Trap"),
        ("HIPHOP BATTLE TRAP", "Hip-Hop Trap"),
        ("HIPHOP BATTLE TWERK", "Hip-Hop Trap"),
        ("HIPHOP BATTLE", "Hip-Hop"),
        ("HIPHOP BEATS 1", "Hip-Hop"),
        ("HIPHOP BEATS BATTLE 1", "Hip-Hop"),
        ("HIPHOP BEATS BATTLE", "Hip-Hop"),
        ("HIPHOP BEATS CHILL", "Hip-Hop"),
        ("HIPHOP BEATS ELECTRO", "Hip-Hop"),
        ("HIPHOP BEATS GLITCH", "Glitch Hop"),
        ("HIPHOP BEATS JAM 1", "Hip-Hop"),
        ("HIPHOP BEATS JAM", "Hip-Hop"),
        ("HIPHOP BEATS POPPING JAM", "Hip-Hop"),
        ("HIPHOP BEATS POPPING", "Hip-Hop"),
        ("HIPHOP BEATS TRAP", "Hip-Hop Trap"),
        ("HIPHOP BEATS", "Hip-Hop"),
        ("HIPHOP CHILL 1", "Hip-Hop"),
        ("HIPHOP CHILL", "Hip-Hop"),
        ("HIPHOP CLUB", "Hip-Hop"),
        ("HIPHOP DANCEHALL", "Dancehall"),
        ("HIPHOP ELECTRO", "Electro"),
        ("HIPHOP FUTURE BASS", "Hip-Hop"),
        ("HIPHOP G-FUNK", "Hip-Hop G-Funk"),
        ("HIPHOP INSTRUMENTAL 1", "Hip-Hop"),
        ("HIPHOP INSTRUMENTAL 90s", "Hip-Hop 90s"),
        ("HIPHOP INSTRUMENTAL BREAKS", "Hip-Hop"),
        ("HIPHOP INSTRUMENTAL CHILL", "Hip-Hop"),
        ("HIPHOP INSTRUMENTAL CLUB", "Hip-Hop"),
        ("HIPHOP INSTRUMENTAL G-FUNK", "Hip-Hop G-Funk"),
        ("HIPHOP INSTRUMENTAL JAM 1", "Hip-Hop"),
        ("HIPHOP INSTRUMENTAL JAM", "Hip-Hop"),
        ("HIPHOP INSTRUMENTAL PARTY", "Hip-Hop"),
        ("HIPHOP INSTRUMENTAL POP", "Hip-Hop"),
        ("HIPHOP INSTRUMENTAL RNB", "R&B"),
        ("HIPHOP INSTRUMENTAL SUOMIRAP", "Hip-Hop Suomirap"),
        ("HIPHOP INSTRUMENTAL", "Hip-Hop"),
        ("HIPHOP JAM 1", "Hip-Hop"),
        ("HIPHOP JAM 90s", "Hip-Hop 90s"),
        ("HIPHOP JAM BEATS", "Hip-Hop"),
        ("HIPHOP JAM BREAKS", "Hip-Hop"),
        ("HIPHOP JAM CHILL", "Hip-Hop"),
        ("HIPHOP JAM EDITS", "Hip-Hop"),
        ("HIPHOP JAM G-FUNK", "Hip-Hop G-Funk"),
        ("HIPHOP JAM NEW", "Hip-Hop"),
        ("HIPHOP JAM RNB", "Hip-Hop"),
        ("HIPHOP JAM", "Hip-Hop"),
        ("HIPHOP JERSEY CLUB", "Jersey Club"),
        ("HIPHOP MIAMI BASS", "Hip-Hop"),
        ("HIPHOP NEW JACK SWING 1", "New Jack Swing"),
        ("HIPHOP NEW JACK SWING CHILL", "New Jack Swing"),
        ("HIPHOP NEW JACK SWING", "New Jack Swing"),
        ("HIPHOP OLD SCHOOL", "Hip-Hop"),
        ("HIPHOP PARTY 1", "Hip-Hop"),
        ("HIPHOP PARTY 90s", "Hip-Hop 90s"),
        ("HIPHOP PARTY BREAKS", "Hip-Hop"),
        ("HIPHOP PARTY", "Hip-Hop"),
        ("HIPHOP RNB 1", "R&B"),
        ("HIPHOP RNB 90s", "R&B"),
        ("HIPHOP RNB CHILL 1", "R&B"),
        ("HIPHOP RNB CHILL", "R&B"),
        ("HIPHOP RNB CLUB", "R&B"),
        ("HIPHOP RNB EDITS", "R&B"),
        ("HIPHOP RNB", "R&B"),
        ("HIPHOP SAMPLE", "Hip-Hop"),
        ("HIPHOP SUOMIRAP 1", "Hip-Hop Suomirap"),
        ("HIPHOP SUOMIRAP LOPETUS", "Hip-Hop Suomirap"),
        ("HIPHOP SUOMIRAP", "Hip-Hop Suomirap"),
        ("HIPHOP TRAP 1", "Hip-Hop Trap"),
        ("HIPHOP TRAP POP", "Hip-Hop Trap"),
        ("HIPHOP TRAP", "Hip-Hop Trap"),
        ("HIPHOP", "Hip-Hop"),
        ("HOUSE 1", "House"),
        ("HOUSE ACID", "House Acid"),
        ("HOUSE AFRO 1", "House Afro"),
        ("HOUSE AFRO AMAPIANO", "Amapiano"),
        ("HOUSE AFRO BEATS", "Afrobeats"),
        ("HOUSE AFRO JAM", "House Afro"),
        ("HOUSE AFRO LATIN CLUB", "House Latin"),
        ("HOUSE AFRO LATIN", "House Latin"),
        ("HOUSE AFRO POP", "House Afro"),
        ("HOUSE AFRO TRIBAL CLUB", "House Tribal"),
        ("HOUSE AFRO TRIBAL JAM", "House Tribal"),
        ("HOUSE AFRO TRIBAL", "House Tribal"),
        ("HOUSE AFRO", "House Afro"),
        ("HOUSE BAILE FUNK POP", "Baile Funk"),
        ("HOUSE BAILE FUNK", "Baile Funk"),
        ("HOUSE BALTIMORE", "Baltimore Club"),
        ("HOUSE BASS 1", "House"),
        ("HOUSE BASS CLUB", "House"),
        ("HOUSE BASS FUTURE", "House Future"),
        ("HOUSE BASS POP", "House"),
        ("HOUSE BASS UG 1", "House"),
        ("HOUSE BASS UG", "House"),
        ("HOUSE BASS", "House"),
        ("HOUSE BIG ROOM", "House"),
        ("HOUSE BOOGIE", "House"),
        ("HOUSE BREAKBEAT", "Breakbeat"),
        ("HOUSE BROKEN BEAT", "Broken Beat"),
        ("HOUSE CHILL 1", "House"),
        ("HOUSE CHILL AMBIENT", "House"),
        ("HOUSE CHILL", "House"),
        ("HOUSE DEEP 1", "House Deep"),
        ("HOUSE DEEP BASS 1", "House Deep"),
        ("HOUSE DEEP BASS", "House Deep"),
        ("HOUSE DEEP CHILL 1", "House Deep"),
        ("HOUSE DEEP JAM 1", "House Deep"),
        ("HOUSE DEEP JAM", "House Deep"),
        ("HOUSE DEEP OLD 1", "House Deep"),
        ("HOUSE DEEP OLD JAM 1", "House Deep"),
        ("HOUSE DEEP OLD JAM", "House Deep"),
        ("HOUSE DEEP OLD", "House Deep"),
        ("HOUSE DEEP RAW", "House Deep"),
        ("HOUSE DEEP TECH 1", "House Deep"),
        ("HOUSE DEEP TECH", "House Deep"),
        ("HOUSE DEEP VOGUE", "House Deep"),
        ("HOUSE DEEP", "House Deep"),
        ("HOUSE DISCO 1", "House Disco"),
        ("HOUSE DISCO JAM", "House Disco"),
        ("HOUSE DISCO", "House Disco"),
        ("HOUSE ELECTRO", "House Electro"),
        ("HOUSE ELECTRONICA", "House"),
        ("HOUSE EURODANCE NEW", "Eurodance"),
        ("HOUSE EURODANCE", "Eurodance"),
        ("HOUSE FUNKY JAM", "House Funky"),
        ("HOUSE FUNKY", "House Funky"),
        ("HOUSE JAM CHILL", "House"),
        ("HOUSE JAM", "House"),
        ("HOUSE JAZZY", "House"),
        ("HOUSE MAINSTREAM INSTRUMENTAL", "House"),
        ("HOUSE MAINSTREAM", "House"),
        ("HOUSE MINIMAL", "House"),
        ("HOUSE MOOMBAHTON", "Moombahton"),
        ("HOUSE OLD SCHOOL 1", "House"),
        ("HOUSE OLD SCHOOL CHILL", "House"),
        ("HOUSE OLD SCHOOL DISCO", "House"),
        ("HOUSE OLD SCHOOL HIP", "House"),
        ("HOUSE OLD SCHOOL JAM", "House"),
        ("HOUSE OLD SCHOOL POP", "House"),
        ("HOUSE OLD SCHOOL REMIX", "House"),
        ("HOUSE OLD SCHOOL VOGUE", "House"),
        ("HOUSE OLD SCHOOL", "House"),
        ("HOUSE PIANO", "House"),
        ("HOUSE POP CLUB INSTRUMENTAL", "House"),
        ("HOUSE POP CLUB", "House"),
        ("HOUSE PROGRESSIVE CLUB", "House Progressive"),
        ("HOUSE PROGRESSIVE", "House Progressive"),
        ("HOUSE RAVE NU", "Rave"),
        ("HOUSE RAVE OLD SCHOOL", "Rave"),
        ("HOUSE RAVE", "House"),
        ("HOUSE REMIX", "House"),
        ("HOUSE SOULFUL CHILL", "House Soulful"),
        ("HOUSE SOULFUL VOCAL", "House Soulful"),
        ("HOUSE SOULFUL", "House Soulful"),
        ("HOUSE TECH 1", "House Tech"),
        ("HOUSE TECH CLUB", "House Tech"),
        ("HOUSE TECH DARK 1", "House Tech"),
        ("HOUSE TECH DARK", "House Tech"),
        ("HOUSE TECH JAM", "House Tech"),
        ("HOUSE TECH VOGUE 1", "House Tech"),
        ("HOUSE TECH VOGUE", "House Tech"),
        ("HOUSE TECH", "House Tech"),
        ("HOUSE TECHNO DEEP", "Techno"),
        ("HOUSE TECHNO OLD SCHOOL", "Techno"),
        ("HOUSE TECHNO", "Techno"),
        ("HOUSE TRANCE", "Trance"),
        ("HOUSE UK BEATS", "Electronic"),
        ("HOUSE UK FUNKY", "UK Funky"),
        ("HOUSE UK GARAGE", "UK Garage"),
        ("HOUSE VOGUE BEATS 1", "Vogue Beats"),
        ("HOUSE VOGUE BEATS ARMS HANDS", "Vogue Beats"),
        ("HOUSE VOGUE BEATS CLUB", "Vogue Beats"),
        ("HOUSE VOGUE BEATS DEEP", "Vogue Beats"),
        ("HOUSE VOGUE BEATS HARD", "Vogue Beats"),
        ("HOUSE VOGUE BEATS RUNWAY", "Vogue Beats"),
        ("HOUSE VOGUE BEATS", "Vogue Beats"),
        ("HOUSE VOGUE FEMME 1", "Vogue Beats"),
        ("HOUSE VOGUE FEMME VOCAL", "Vogue Beats"),
        ("HOUSE VOGUE FEMME", "Vogue Beats"),
        ("HOUSE VOGUE JERSEY CLUB", "Jersey Club"),
        ("HOUSE VOGUE NEW WAY", "House"),
        ("HOUSE VOGUE OLD WAY", "House"),
        ("HOUSE VOGUE", "House"),
        ("HOUSE", "House"),
        ("INDIE DANCE", "Indie Dance"),
        ("INDIE ELECTRO", "Electro"),
        ("INDIE SYNTHWAVE 1", "Synthwave"),
        ("INDIE SYNTHWAVE", "Synthwave"),
        ("JAZZ", "Jazz"),
        ("LATIN CLUB", "Latin"),
        ("LATIN EDIT", "Latin"),
        ("LATIN", "Latin"),
        ("POP 00s", "Pop"),
        ("POP 1", "Pop"),
        ("POP 80s SYNTH", "Pop 80s"),
        ("POP 80s", "Pop 80s"),
        ("POP 90s EURODANCE", "Eurodance"),
        ("POP 90s", "Pop 90s"),
        ("POP CHILL 1", "Pop"),
        ("POP CHILL HITAAT", "Pop"),
        ("POP CHILL", "Pop"),
        ("POP CLASSICAL", "Classical"),
        ("POP EDITS", "Pop"),
        ("POP INSTRUMENTAL", "Pop"),
        ("POP MAINSTREAM INSTRUMENTAL", "Pop"),
        ("POP MAINSTREAM", "Pop"),
        ("POP MASHUP", "Pop"),
        ("POP RANDOM", "Pop"),
        ("POP RNB", "Pop"),
        ("POP SUOMI", "Pop Suomi"),
        ("POP SYNTH", "Pop"),
        ("POP", "Pop"),
        ("REGGAE", "Reggae"),
        ("ROCK MASHUP", "Rock"),
        ("ROCK", "Rock"),
    ])
});

static COMMON_SUBSTITUTES: [(&str, &str); 7] = [
    ("\0", "/"),
    ("`", "'"),
    ("´", "'"),
    (" ,", ","),
    ("\\", "/"),
    ("/", " / "),
    ("\u{FFFD}", " "),
];

static REGEX_SUBSTITUTES: LazyLock<[(Regex, &'static str); 5]> = LazyLock::new(|| {
    [
        // Replace various opening bracket types with "("
        (
            Regex::new(r"[\[{]+").expect("Failed to compile opening brackets regex"),
            "(",
        ),
        // Replace various closing bracket types with ")"
        (
            Regex::new(r"[]}]+").expect("Failed to compile closing brackets regex"),
            ")",
        ),
        // Collapse repeated commas into one
        (
            Regex::new(r",(?:\s*,)+").expect("Failed to compile repeated commas regex"),
            ",",
        ),
        // Add a space after a comma not already followed by a space
        (
            Regex::new(r",(\S)").expect("Failed to compile comma space regex"),
            ", $1",
        ),
        // Collapse multiple spaces into a single space
        (
            Regex::new(r"\s{2,}").expect("Failed to compile multiple spaces regex"),
            " ",
        ),
    ]
});

/// Matches a comma followed by more commas, with optional whitespace between them
static RE_REPEATED_COMMAS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r",(?:\s*,)+").expect("Failed to compile repeated commas regex"));

/// Map various genres to the correct version
static REGEX_MAPPINGS: LazyLock<[(Regex, &'static str); 57]> = LazyLock::new(|| {
    [
        (
            Regex::new(r"(?i)\br\s*[&'n]*\s*b\b").expect("Failed to compile R&B regex"),
            "R&B",
        ),
        (
            Regex::new(r"(?i)\bother\b").expect("Failed to compile other remove regex"),
            "",
        ),
        (
            Regex::new(r"(?i)\bvarious\b").expect("Failed to compile various regex"),
            "",
        ),
        (
            Regex::new(r"(?i)\bAccapella\b").expect("Failed to compile Acapella regex"),
            "Acapella",
        ),
        (
            Regex::new(r"(?i)\bHip Hop\b").expect("Failed to compile Hip Hop regex"),
            "Hip-Hop",
        ),
        (
            Regex::new(r"(?i)\bHip / Hop\b").expect("Failed to compile Hip / Hop regex"),
            "Hip-Hop",
        ),
        (
            Regex::new(r"(?i)\bHip-Hop 90's\b").expect("Failed to compile Hip-Hop 90's regex"),
            "Hip-Hop 90s",
        ),
        (
            Regex::new(r"(?i)\bHip-Hop 80's\b").expect("Failed to compile Hip-Hop 80's regex"),
            "Hip-Hop 80s",
        ),
        (
            Regex::new(r"(?i)\b90's Hip-Hop\b").expect("Failed to compile 90's Hip-Hop regex"),
            "Hip-Hop 90s",
        ),
        (
            Regex::new(r"(?i)\b80's Hip-Hop\b").expect("Failed to compile 80's Hip-Hop regex"),
            "Hip-Hop 80s",
        ),
        (
            Regex::new(r"(?i)\bHip-Hop / Rap\b").expect("Failed to compile Hip-Hop / Rap regex"),
            "Hip-Hop",
        ),
        (
            Regex::new(r"(?i)\bRap & Hip-Hop\b").expect("Failed to compile Rap & Hip-Hop regex"),
            "Hip-Hop",
        ),
        (
            Regex::new(r"(?i)^Rap$").expect("Failed to compile Rap regex"),
            "Hip-Hop",
        ),
        (
            Regex::new(r"(?i)\bNu Disco / Disco\b").expect("Failed to compile Nu Disco / Disco regex"),
            "Disco Nu",
        ),
        (
            Regex::new(r"(?i)\bSoul / Funk / Disco\b").expect("Failed to compile Soul / Funk / Disco regex"),
            "Funk",
        ),
        (
            Regex::new(r"(?i)\bFunk / Soul\b").expect("Failed to compile Funk / Soul regex"),
            "Soul",
        ),
        (
            Regex::new(r"(?i)\bSoul / Funk\b").expect("Failed to compile Soul / Funk regex"),
            "Soul",
        ),
        (
            Regex::new(r"(?i)\bAfro beats\b").expect("Failed to compile Afro beats regex"),
            "Afrobeats",
        ),
        (
            Regex::new(r"(?i)\bblend\b").expect("Failed to compile blend regex"),
            "Mashup",
        ),
        (
            Regex::new(r#"(?i)\bDrum\s+['"]?n['"]?\s+Bass\b"#).expect("Failed to compile Drum N Bass regex"),
            "Drum & Bass",
        ),
        (
            Regex::new(r"(?i)\bDnB\b").expect("Failed to compile DnB regex"),
            "Drum & Bass",
        ),
        (
            Regex::new(r"(?i)\bD'n'B\b").expect("Failed to compile D'n'B regex"),
            "Drum & Bass",
        ),
        (
            Regex::new(r"(?i)\bD&B\b").expect("Failed to compile D&B regex"),
            "Drum & Bass",
        ),
        (
            Regex::new(r"(?i)\bDisco, Funk\b").expect("Failed to compile Disco, Funk regex"),
            "Disco",
        ),
        (
            Regex::new(r"(?i)\bDisco Funk\b").expect("Failed to compile Disco Funk regex"),
            "Disco",
        ),
        (
            Regex::new(r"(?i)\bFunk / Boogie\b").expect("Failed to compile Funk / Boogie regex"),
            "Funk Boogie",
        ),
        (
            Regex::new(r"(?i)\bHouse / Funk\b").expect("Failed to compile House / Funk regex"),
            "House",
        ),
        (
            Regex::new(r"(?i)\bHousemusic\b").expect("Failed to compile Housemusic regex"),
            "House",
        ),
        (
            Regex::new(r"(?i)^House, Deep House\b").expect("Failed to compile House, Deep House regex"),
            "House Deep",
        ),
        (
            Regex::new(r"(?i)^West Coast$").expect("Failed to compile West Coast regex"),
            "Hip-Hop West Coast",
        ),
        (
            Regex::new(r"(?i)^West Coast, Hip-Hop$").expect("Failed to compile West Coast, Hip-Hop regex"),
            "Hip-Hop West Coast",
        ),
        (
            Regex::new(r"(?i)^Dance, Electro Pop$").expect("Failed to compile Dance, Electro Pop regex"),
            "Dance",
        ),
        (
            Regex::new(r"(?i)^90s X Golden Era$").expect("Failed to compile 90s X Golden Era regex"),
            "Hip-Hop 90s",
        ),
        (
            Regex::new(r"(?i)\bB-more\b").expect("Failed to compile B-more regex"),
            "Baltimore Club",
        ),
        (
            Regex::new(r"(?i)\bBmore\b").expect("Failed to compile Bmore regex"),
            "Baltimore Club",
        ),
        (
            Regex::new(r"(?i)\bBreaks, Funk\b").expect("Failed to compile Breaks, Funk regex"),
            "Funk Breaks",
        ),
        (
            Regex::new(r"(?i)\bClassic House\b").expect("Failed to compile Classic House regex"),
            "House Old School",
        ),
        (
            Regex::new(r"(?i)\bHouse Classic\b").expect("Failed to compile House Classic regex"),
            "House Old School",
        ),
        (
            Regex::new(r"(?i)^Italo$").expect("Failed to compile Italo regex"),
            "Disco Italo",
        ),
        (
            Regex::new(r"(?i)\b70's\b").expect("Failed to compile 70's regex"),
            "70s",
        ),
        (
            Regex::new(r"(?i)\b80's\b").expect("Failed to compile 80's regex"),
            "80s",
        ),
        (
            Regex::new(r"(?i)\b90's\b").expect("Failed to compile 90's regex"),
            "90s",
        ),
        (
            Regex::new(r"(?i)\bWestcoast\b").expect("Failed to compile Westcoast regex"),
            "West Coast",
        ),
        (
            Regex::new(r"(?i)\bHip-Hop, West(?: Coast)?\b").expect("Failed to compile Hip-Hop, West Coast regex"),
            "Hip-Hop West Coast",
        ),
        (
            Regex::new(r"(?i)\bNu-Disco\b").expect("Failed to compile Nu-Disco regex"),
            "Nu Disco",
        ),
        (
            Regex::new(r"(?i)\bNuFunk\b").expect("Failed to compile NuFunk regex"),
            "Nu Funk",
        ),
        (
            Regex::new(r"(?i)\bItaly Disco\b").expect("Failed to compile Italy Disco regex"),
            "Italo Disco",
        ),
        (
            Regex::new(r"(?i)\bAfroHouse\b").expect("Failed to compile AfroHouse regex"),
            "Afro House",
        ),
        (
            Regex::new(r"(?i)^Soulful House Deep$").expect("Failed to compile Soulful House Deep regex"),
            "House Soulful Deep",
        ),
        (
            Regex::new(r"(?i)\bHip-Hop (?:Classic\b|\(Old School\))").expect("Failed to compile Hip-Hop Classic regex"),
            "Hip-Hop Old School",
        ),
        (
            Regex::new(r"(?i)\bSoul and R&B\b").expect("Failed to compile Soul and R&B regex"),
            "Soul, R&B",
        ),
        (
            Regex::new(r"(?i)\bHi-NRG\b").expect("Failed to compile Hi-NRG regex"),
            "Hi-NRG",
        ),
        (Regex::new(r"\bUk\b").expect("Failed to compile Uk regex"), "UK"),
        // A classic decade is only the decade, so it sorts with the other tracks of that decade
        (
            Regex::new(r"(?i)^Classics? X (\d{2,4}s)$").expect("Failed to compile Classic X decade regex"),
            "$1",
        ),
        // Joins the tracks tagged "Hip-Hop X R&B" with the ones tagged "Hip-Hop R&B"
        (
            Regex::new(r"(?i)\bHip-Hop X R&B\b").expect("Failed to compile Hip-Hop X R&B regex"),
            "Hip-Hop R&B",
        ),
        // DJ pools separate the genres of a list with an "X"
        (
            Regex::new(r"(?i)\s+x\s+").expect("Failed to compile X separator regex"),
            ", ",
        ),
        // Eurodance is one word, unlike the wide-first genres, so the main genre ordering never splits it
        (
            Regex::new(r"(?i)\b(?:House,? Eurodance|Euro[- ]?(?:Dance|House)|Dance, Euro|Italodance)\b")
                .expect("Failed to compile Eurodance regex"),
            "Eurodance",
        ),
    ]
});

/// Matches a pair of parentheses with nothing but whitespace between them.
static RE_EMPTY_PARENTHESES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\(\s*\)").expect("Failed to compile empty parentheses regex"));

/// Matches a chart genre such as "2017 charts", capturing its year.
static RE_CHARTS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(\d{4}) charts?$").expect("Failed to compile charts regex"));

/// Format genre tag.
///
/// The passes repeat until the result no longer changes,
/// so formatting the result again gives the same result.
#[must_use]
pub fn format_genre(genre: &str) -> String {
    formatting::format_until_stable(genre.to_string(), |genre| format_genre_once(genre))
}

/// Return the year of a chart genre such as "2017 charts", which formats to "Pop".
///
/// The year belongs in the year tag of the track, since the genre keeps only "Pop".
#[must_use]
pub fn charts_year(genre: &str) -> Option<u16> {
    RE_CHARTS
        .captures(genre.trim())
        .and_then(|captures| captures.get(1))
        .and_then(|year| year.as_str().parse().ok())
}

/// Apply one pass of the genre formatting rules.
fn format_genre_once(genre: &str) -> String {
    let mut formatted_genre = genre.trim().to_string();
    if formatted_genre.chars().count() < 3 {
        return String::new();
    }

    for (pattern, replacement) in &COMMON_SUBSTITUTES {
        formatting::replace_literal(&mut formatted_genre, pattern, replacement);
    }

    for (regex, replacement) in REGEX_SUBSTITUTES.iter() {
        formatting::replace_regex(&mut formatted_genre, regex, replacement);
    }
    formatting::collapse_unbalanced_parentheses(&mut formatted_genre);
    formatting::replace_regex(&mut formatted_genre, &RE_EMPTY_PARENTHESES, "");

    for (regex, replacement) in REGEX_MAPPINGS.iter() {
        formatting::replace_regex(&mut formatted_genre, regex, replacement);
    }
    formatting::replace_regex(&mut formatted_genre, &RE_CHARTS, "Pop");

    formatting::replace_literal(&mut formatted_genre, "Original Samples / ", "");
    formatting::replace_literal(&mut formatted_genre, " / ", ", ");

    format_genre_items(&mut formatted_genre);
    formatting::fix_whitespace(&mut formatted_genre);

    formatting::replace_literal(&mut formatted_genre, " / ", ", ");

    // Separators without a genre between them leave empty list items behind
    formatting::replace_regex(&mut formatted_genre, &RE_REPEATED_COMMAS, ",");
    let trimmed = formatted_genre.trim_matches(|character: char| character == ',' || character.is_whitespace());
    if trimmed.len() != formatted_genre.len() {
        formatted_genre = trimmed.to_string();
    }

    remove_duplicate_genres(&mut formatted_genre);

    // The rules can shorten a genre below the minimum length, which a second run would then clear
    if formatted_genre.chars().count() < 3 {
        formatted_genre.clear();
    }
    formatted_genre
}

/// Remove the repeated genres of a comma separated list, ignoring case and keeping the first one.
///
/// For example, "Pop, Pop" becomes "Pop".
fn remove_duplicate_genres(genre: &mut String) {
    if !genre.contains(", ") {
        return;
    }
    let mut unique: Vec<&str> = Vec::new();
    for item in genre.split(", ") {
        if !unique.iter().any(|existing| existing.eq_ignore_ascii_case(item)) {
            unique.push(item);
        }
    }
    let deduplicated = unique.join(", ");
    if deduplicated.len() != genre.len() {
        *genre = deduplicated;
    }
}

/// Format each item of a comma separated genre list so that it sorts with the other tracks of its main genre.
fn format_genre_items(genre: &mut String) {
    let formatted = genre.split(", ").map(format_genre_item).collect::<Vec<_>>().join(", ");
    if formatted != *genre {
        *genre = formatted;
    }
}

/// Format one genre so that the main genre comes first, followed by the narrower style and the decade or year.
///
/// For example, "90s R&B" becomes "R&B 90s", "Indie Hip-Hop" becomes "Hip-Hop Indie",
/// and "Hip-Hop 24" becomes "Hip-Hop 2024".
fn format_genre_item(item: &str) -> String {
    let mut words: Vec<String> = item.split_whitespace().map(normalize_word).collect();
    if words.is_empty() {
        return item.to_string();
    }
    collapse_repeated_words(&mut words);
    move_leading_decade_last(&mut words);
    complete_trailing_decade_or_year(&mut words);
    replace_rap_with_hip_hop(&mut words);
    move_main_genre_first(&mut words);
    words.join(" ")
}

/// Give a main genre its canonical spelling, and capitalize a word written in lowercase letters only.
///
/// This keeps "Funk afrobeat" and "Funk Afrobeat" in one sort group.
fn normalize_word(word: &str) -> String {
    if let Some(main_genre) = main_genre(word) {
        return main_genre.to_string();
    }
    let is_lowercase = word
        .chars()
        .all(|character| character.is_alphabetic() && character.is_lowercase());
    if !is_lowercase || LOWERCASE_WORDS.contains(&word) {
        return word.to_string();
    }
    let mut characters = word.chars();
    characters
        .next()
        .map_or_else(String::new, |first| first.to_uppercase().chain(characters).collect())
}

/// Keep one half of a genre whose words repeat, so "R&B R&B" becomes "R&B" and "Top 40 Top 40" becomes "Top 40".
fn collapse_repeated_words(words: &mut Vec<String>) {
    let half = words.len() / 2;
    if half == 0 || !words.len().is_multiple_of(2) {
        return;
    }
    let (first_half, second_half) = words.split_at(half);
    if first_half
        .iter()
        .zip(second_half)
        .all(|(first, second)| first.eq_ignore_ascii_case(second))
    {
        words.truncate(half);
    }
}

/// Move a decade at the start to the end, so "1990s Hip-Hop" becomes "Hip-Hop 90s".
fn move_leading_decade_last(words: &mut Vec<String>) {
    if words.len() > 1
        && let Some(decade) = words.first().and_then(|word| decade_label(word))
    {
        words.remove(0);
        words.push(decade);
    }
}

/// Write a trailing decade or year in full.
///
/// A decade before 2000 has two digits and a later one four, so "Hip-Hop 1990s" becomes "Hip-Hop 90s",
/// and a decade without its "s" gains one, so "R&B 80" becomes "R&B 80s".
/// A two-digit year from "00" to "29" is a release year of a DJ pool, so "Hip-Hop 24" becomes "Hip-Hop 2024".
/// Chart sizes such as "Top 10" stay.
fn complete_trailing_decade_or_year(words: &mut [String]) {
    let [.., previous, last] = words else {
        return;
    };
    if let Some(decade) = decade_label(last) {
        *last = decade;
        return;
    }
    if last.len() != 2 || !last.bytes().all(|byte| byte.is_ascii_digit()) || previous.eq_ignore_ascii_case("Top") {
        return;
    }
    match last.parse::<u8>() {
        Ok(50 | 60 | 70 | 80 | 90) => last.push('s'),
        Ok(0..=29) => last.insert_str(0, "20"),
        _ => {}
    }
}

/// Turn a rap style into a Hip-Hop style, so "West Coast Rap" becomes "Hip-Hop West Coast".
fn replace_rap_with_hip_hop(words: &mut Vec<String>) {
    if words.len() > 1 && words.last().is_some_and(|word| word.eq_ignore_ascii_case("Rap")) {
        words.pop();
        if words.first().is_none_or(|word| word != "Hip-Hop") {
            words.insert(0, "Hip-Hop".to_string());
        }
    }
}

/// Move a trailing main genre in front of the narrower style, keeping a trailing decade or year last.
///
/// For example, "Nu Disco" becomes "Disco Nu" and "Indie Hip-Hop 90s" becomes "Hip-Hop Indie 90s".
/// A genre that already starts with a main genre, joins genres with "&" or "and",
/// or is an established name such as "Baile Funk" keeps its order.
fn move_main_genre_first(words: &mut [String]) {
    let style_end = if words.len() > 1 && words.last().is_some_and(|word| is_decade_or_year(word)) {
        words.len() - 1
    } else {
        words.len()
    };
    let Some(style) = words.get_mut(..style_end) else {
        return;
    };
    let [first, .., last] = &*style else {
        return;
    };
    if main_genre(first).is_some()
        || main_genre(last).is_none()
        || style.iter().any(|word| word == "&" || word == "and")
    {
        return;
    }
    let name = style.join(" ");
    if KEPT_GENRE_NAMES.iter().any(|kept| kept.eq_ignore_ascii_case(&name)) {
        return;
    }
    style.rotate_right(1);
}

/// Return the canonical spelling of a main genre.
fn main_genre(word: &str) -> Option<&'static str> {
    MAIN_GENRES.iter().find(|main| main.eq_ignore_ascii_case(word)).copied()
}

/// Return a decade such as "1990s", "90s", or "2010s" with two digits before 2000 and four after.
///
/// "00s", "10s", and "20s" are the decades of this century.
fn decade_label(word: &str) -> Option<String> {
    let digits = word.strip_suffix('s')?;
    if !matches!(digits.len(), 2 | 4) || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let year: u16 = digits.parse().ok()?;
    if !year.is_multiple_of(10) {
        return None;
    }
    let label = match year {
        0..=20 => format!("{}s", 2000 + year),
        30..=90 | 2000.. => format!("{year}s"),
        1900..=1999 => format!("{}s", year - 1900),
        _ => return None,
    };
    Some(label)
}

/// Return `true` for a decade such as "90s" or "2010s", or a year such as "2024".
fn is_decade_or_year(word: &str) -> bool {
    decade_label(word).is_some() || (word.len() == 4 && word.bytes().all(|byte| byte.is_ascii_digit()))
}

#[cfg(test)]
mod test_genre_formatting {
    use super::*;

    #[test]
    fn collapses_a_repeated_closing_parenthesis_without_a_pair() {
        assert_eq!(format_genre("Funk ())"), "Funk");
        assert_eq!(format_genre("Funk (Soul))"), "Funk (Soul)");
    }

    #[test]
    fn removes_a_repeated_genre() {
        assert_eq!(format_genre("Pop / Pop"), "Pop");
        assert_eq!(format_genre("Pop, Rock, pop"), "Pop, Rock");
    }

    #[test]
    fn test_rnb() {
        assert_eq!(format_genre(" Rnb   "), "R&B");
        assert_eq!(format_genre("R'n'B"), "R&B");
        assert_eq!(format_genre("R&B"), "R&B");
    }

    #[test]
    fn test_formatting() {
        assert_eq!(format_genre("Hip\\Hop"), "Hip-Hop");
        assert_eq!(format_genre("Hip/Hop"), "Hip-Hop");
        assert_eq!(format_genre("Hip  Hop"), "Hip-Hop");
        assert_eq!(format_genre("Hip / Hop"), "Hip-Hop");
        assert_eq!(format_genre("Jazz\u{FFFD}Blues"), "Jazz Blues");
        assert_eq!(format_genre("Hi"), "");
    }

    #[test]
    fn test_genre_mappings() {
        assert_eq!(format_genre(" other "), "");
        assert_eq!(format_genre("Other"), "");
        assert_eq!(format_genre("Funk 80's"), "Funk 80s");
        assert_eq!(format_genre("Hip-Hop 80's"), "Hip-Hop 80s");
        assert_eq!(format_genre("Hip-Hop 90's"), "Hip-Hop 90s");
        assert_eq!(format_genre("90's"), "90s");
        assert_eq!(format_genre("70's"), "70s");
        assert_eq!(format_genre("Hip-Hop / Rap"), "Hip-Hop");
        assert_eq!(format_genre("Nu Disco / Disco"), "Disco Nu");
        assert_eq!(format_genre("Soul / Funk / Disco"), "Funk");
        assert_eq!(format_genre("Funk / Soul"), "Soul");
        assert_eq!(format_genre("Soul / Funk"), "Soul");
        assert_eq!(format_genre("Funk / Boogie"), "Funk Boogie");
        assert_eq!(format_genre("House / Funk"), "House");
    }

    #[test]
    fn test_drum_and_bass() {
        assert_eq!(format_genre("D&B"), "Drum & Bass");
        assert_eq!(format_genre("DnB"), "Drum & Bass");
        assert_eq!(format_genre("D'n'B"), "Drum & Bass");
        assert_eq!(format_genre("Drum N Bass"), "Drum & Bass");
        assert_eq!(format_genre("Drum 'n' Bass"), "Drum & Bass");
        assert_eq!(format_genre("drum n bass"), "Drum & Bass");
    }

    #[test]
    fn test_house_genre_reordering() {
        assert_eq!(format_genre("Deep    House"), "House Deep");
        assert_eq!(format_genre("Progressive House"), "House Progressive");
    }

    #[test]
    fn empty_string_returns_empty() {
        assert_eq!(format_genre(""), "");
    }

    #[test]
    fn whitespace_only_returns_empty() {
        assert_eq!(format_genre("   "), "");
        assert_eq!(format_genre("\t"), "");
        assert_eq!(format_genre("  \t  "), "");
    }

    #[test]
    fn short_strings_return_empty() {
        // Genres shorter than 3 characters are cleared
        assert_eq!(format_genre("Hi"), "");
        assert_eq!(format_genre("AB"), "");
        assert_eq!(format_genre("X"), "");
    }

    #[test]
    fn already_correct_genre_unchanged() {
        assert_eq!(format_genre("House"), "House");
        assert_eq!(format_genre("Funk"), "Funk");
        assert_eq!(format_genre("Disco"), "Disco");
        assert_eq!(format_genre("Jazz"), "Jazz");
        assert_eq!(format_genre("Electronica"), "Electronica");
    }

    #[test]
    fn rnb_variations_all_map_to_same_value() {
        let expected = "R&B";
        assert_eq!(format_genre("R&B"), expected);
        assert_eq!(format_genre("RnB"), expected);
        assert_eq!(format_genre("R'n'B"), expected);
        assert_eq!(format_genre("R n B"), expected);
        assert_eq!(format_genre(" Rnb   "), expected);
    }

    #[test]
    fn unknown_genre_passes_through() {
        assert_eq!(format_genre("Polka"), "Polka");
        assert_eq!(format_genre("Zydeco"), "Zydeco");
        assert_eq!(format_genre("  Samba  "), "Samba");
    }

    #[test]
    fn leading_and_trailing_whitespace_trimmed() {
        assert_eq!(format_genre("  House  "), "House");
        assert_eq!(format_genre("  Funk  "), "Funk");
    }
}

#[cfg(test)]
mod test_genre_stable_formatting {
    use super::*;

    /// Assert that the genre formats to the expected value and that formatting it again changes nothing.
    fn assert_stable_genre(genre: &str, expected: &str) {
        let formatted = format_genre(genre);
        assert_eq!(formatted, expected);
        assert_eq!(format_genre(&formatted), formatted);
    }

    #[test]
    fn clears_genre_that_formats_below_minimum_length() {
        assert_stable_genre("( / ", "");
    }

    #[test]
    fn removes_empty_list_items() {
        assert_stable_genre("//Artist", "Artist");
        assert_stable_genre("Funk / / Soul", "Funk, Soul");
    }

    #[test]
    fn collapses_repeated_commas() {
        assert_stable_genre("Funk,,Soul", "Funk, Soul");
        assert_stable_genre("Funk  ,Soul", "Funk, Soul");
    }
}

#[cfg(test)]
mod test_genre_format_multiple_genres {
    use super::*;

    #[test]
    fn slash_separated_genres_become_comma_separated() {
        // " / " is replaced with ", "
        assert_eq!(format_genre("Jazz / Blues"), "Jazz, Blues");
    }

    #[test]
    fn compound_house_genres_reordered() {
        assert_eq!(format_genre("Deep House"), "House Deep");
        assert_eq!(format_genre("Tech House"), "House Tech");
        assert_eq!(format_genre("Progressive House"), "House Progressive");
    }

    #[test]
    fn specific_compound_mappings() {
        assert_eq!(format_genre("Nu Disco / Disco"), "Disco Nu");
        assert_eq!(format_genre("Soul / Funk / Disco"), "Funk");
        assert_eq!(format_genre("Funk / Soul"), "Soul");
        assert_eq!(format_genre("Funk / Boogie"), "Funk Boogie");
        assert_eq!(format_genre("House / Funk"), "House");
    }

    #[test]
    fn house_deep_house_compound() {
        assert_eq!(format_genre("House, Deep House"), "House Deep");
    }

    #[test]
    fn original_samples_prefix_removed() {
        assert_eq!(format_genre("Original Samples / Funk"), "Funk");
        assert_eq!(format_genre("Original Samples / Jazz"), "Jazz");
    }
}

#[cfg(test)]
mod test_genre_sort_order {
    use super::*;

    /// Assert that the genre formats to the expected value and that formatting it again changes nothing.
    fn assert_sorts_as(genre: &str, expected: &str) {
        let formatted = format_genre(genre);
        assert_eq!(formatted, expected, "{genre:?}");
        assert_eq!(format_genre(&formatted), formatted, "{genre:?} is not stable");
    }

    #[test]
    fn a_leading_decade_moves_to_the_end() {
        assert_sorts_as("90s R&B", "R&B 90s");
        assert_sorts_as("1990s Hip-Hop", "Hip-Hop 90s");
        assert_sorts_as("2010s Pop", "Pop 2010s");
        assert_sorts_as("Hip-Hop, 80s R&B", "Hip-Hop, R&B 80s");
    }

    #[test]
    fn a_decade_without_its_s_gains_one() {
        assert_sorts_as("Hip-Hop 90", "Hip-Hop 90s");
        assert_sorts_as("R&B 80", "R&B 80s");
        assert_sorts_as("Hip-Hop 90, West Coast", "Hip-Hop 90s, West Coast");
        assert_sorts_as("Hip-Hop 80, Hip-Hop 90s", "Hip-Hop 80s, Hip-Hop 90s");
    }

    #[test]
    fn a_two_digit_year_becomes_the_full_year() {
        assert_sorts_as("Hip-Hop 24", "Hip-Hop 2024");
        assert_sorts_as("R&B 22, Pop", "R&B 2022, Pop");
        assert_sorts_as("Hip-Hop 10, Alternative", "Hip-Hop 2010, Alternative");
    }

    #[test]
    fn chart_numbers_are_not_years() {
        assert_sorts_as("Top 40", "Top 40");
        assert_sorts_as("Top 10", "Top 10");
    }

    #[test]
    fn a_classic_decade_is_only_the_decade() {
        assert_sorts_as("Classic X 80s", "80s");
        assert_sorts_as("Classics X 80s", "80s");
    }

    #[test]
    fn a_trailing_main_genre_moves_to_the_front() {
        assert_sorts_as("Dub Techno", "Techno Dub");
        assert_sorts_as("Deep Techno", "Techno Deep");
        assert_sorts_as("Nu Disco", "Disco Nu");
        assert_sorts_as("Nu-Disco", "Disco Nu");
        assert_sorts_as("Italo Disco", "Disco Italo");
        assert_sorts_as("Italy Disco", "Disco Italo");
        assert_sorts_as("Indie Hip-Hop", "Hip-Hop Indie");
        assert_sorts_as("Conscious Hip-Hop", "Hip-Hop Conscious");
        assert_sorts_as("Smooth Jazz", "Jazz Smooth");
        assert_sorts_as("Classic Rock", "Rock Classic");
        assert_sorts_as("Indie Pop", "Pop Indie");
        assert_sorts_as("NuFunk", "Funk Nu");
        assert_sorts_as("AfroHouse", "House Afro");
        assert_sorts_as("Soulful House Deep", "House Soulful Deep");
        assert_sorts_as("Indie Dance, Nu Disco", "Indie Dance, Disco Nu");
    }

    #[test]
    fn a_decade_stays_last_when_the_main_genre_moves() {
        assert_sorts_as("Indie Hip-Hop 90s", "Hip-Hop Indie 90s");
    }

    #[test]
    fn a_genre_that_starts_with_a_main_genre_keeps_its_order() {
        assert_sorts_as("Hip-Hop R&B", "Hip-Hop R&B");
        assert_sorts_as("Hip-Hop R&B 90s", "Hip-Hop R&B 90s");
        assert_sorts_as("Funk Afrobeat", "Funk Afrobeat");
        assert_sorts_as("Pop Suomi", "Pop Suomi");
    }

    #[test]
    fn established_genre_names_keep_their_order() {
        assert_sorts_as("Baile Funk", "Baile Funk");
        assert_sorts_as("Brazilian Funk", "Brazilian Funk");
        assert_sorts_as("Drum & Bass", "Drum & Bass");
        assert_sorts_as("Melodic House & Techno", "Melodic House & Techno");
        assert_sorts_as("Hip-House", "Hip-House");
        assert_sorts_as("Trip-Hop", "Trip-Hop");
    }

    #[test]
    fn rap_styles_are_hip_hop() {
        assert_sorts_as("West Coast Rap", "Hip-Hop West Coast");
        assert_sorts_as("Gangsta Rap", "Hip-Hop Gangsta");
        assert_sorts_as("Hip-Hop Gangsta Rap", "Hip-Hop Gangsta");
        assert_sorts_as("Alternative rap", "Hip-Hop Alternative");
    }

    #[test]
    fn west_coast_spellings_become_one() {
        assert_sorts_as("Hip-Hop Westcoast", "Hip-Hop West Coast");
        assert_sorts_as("Hip-hop West Coast", "Hip-Hop West Coast");
        assert_sorts_as("Hip-Hop, West Coast", "Hip-Hop West Coast");
        assert_sorts_as("Hip-Hop, West", "Hip-Hop West Coast");
    }

    #[test]
    fn hip_hop_classics_are_old_school() {
        assert_sorts_as("Hip-Hop Classic", "Hip-Hop Old School");
        assert_sorts_as("Hip-Hop (Old School)", "Hip-Hop Old School");
    }

    #[test]
    fn an_x_separates_genres() {
        assert_sorts_as("Hip-Hop X R&B", "Hip-Hop R&B");
        assert_sorts_as("Funk X Disco", "Funk, Disco");
        assert_sorts_as("Soul x Boogie x Jazz", "Soul, Boogie, Jazz");
        assert_sorts_as("Latin Freestyle X Hi-Nrg", "Latin Freestyle, Hi-NRG");
        assert_sorts_as("Trap X Twerk", "Trap, Twerk");
    }

    #[test]
    fn soul_and_rnb_is_a_list() {
        assert_sorts_as("Soul and R&B", "Soul, R&B");
    }

    #[test]
    fn a_repeated_genre_within_an_item_is_removed() {
        assert_sorts_as("R&B R&B", "R&B");
        assert_sorts_as("Pop Pop", "Pop");
        assert_sorts_as("House House", "House");
        assert_sorts_as("Hip-Hop Hip-Hop", "Hip-Hop");
        assert_sorts_as("Top 40 Top 40", "Top 40");
    }

    #[test]
    fn spelling_is_the_same_in_every_sort_group() {
        assert_sorts_as("Funk afrobeat", "Funk Afrobeat");
        assert_sorts_as("Funk, rare groove", "Funk, Rare Groove");
        assert_sorts_as("HOuse", "House");
        assert_sorts_as("hip-Hop", "Hip-Hop");
        assert_sorts_as("disco", "Disco");
        assert_sorts_as("Disco HI-NRG", "Disco Hi-NRG");
        assert_sorts_as("Uk Funky", "UK Funky");
        assert_sorts_as("Uk Garage", "UK Garage");
        assert_sorts_as("Pop, synth Pop, funk", "Pop, Pop Synth, Funk");
    }

    #[test]
    fn short_words_stay_lowercase() {
        assert_sorts_as("Musiques du monde", "Musiques du Monde");
    }
}

#[cfg(test)]
mod test_eurodance {
    use super::*;

    #[test]
    fn every_spelling_is_eurodance() {
        for genre in [
            "Eurodance",
            "House, Eurodance",
            "House Eurodance",
            "Euro-dance",
            "Euro Dance",
            "Dance, Euro",
            "Euro-House",
            "Euro House",
            "Italodance",
        ] {
            let formatted = format_genre(genre);
            assert_eq!(formatted, "Eurodance", "{genre:?}");
            assert_eq!(format_genre(&formatted), formatted, "{genre:?} is not stable");
        }
    }

    #[test]
    fn eurodance_folders_default_to_eurodance() {
        for folder in ["HOUSE EURODANCE", "HOUSE EURODANCE NEW", "POP 90s EURODANCE"] {
            assert_eq!(GENRE_MAPPINGS.get(folder), Some(&"Eurodance"), "{folder}");
        }
    }

    #[test]
    fn eurodance_in_a_list_stays_an_item() {
        assert_eq!(format_genre("Pop, Euro-House"), "Pop, Eurodance");
    }
}

#[cfg(test)]
mod test_charts_genre {
    use super::*;

    #[test]
    fn a_charts_genre_is_pop() {
        assert_eq!(format_genre("2017 charts"), "Pop");
        assert_eq!(format_genre("2019 Charts"), "Pop");
        assert_eq!(format_genre("2017 chart"), "Pop");
    }

    #[test]
    fn the_year_comes_from_a_charts_genre() {
        assert_eq!(charts_year("2017 charts"), Some(2017));
        assert_eq!(charts_year(" 2019 Charts "), Some(2019));
        assert_eq!(charts_year("2017 chart"), Some(2017));
    }

    #[test]
    fn other_genres_have_no_year() {
        assert_eq!(charts_year("Pop"), None);
        assert_eq!(charts_year("Charts"), None);
        assert_eq!(charts_year("2017"), None);
        assert_eq!(charts_year("Hip-Hop 2024"), None);
        assert_eq!(charts_year("Top 40 charts"), None);
    }
}
