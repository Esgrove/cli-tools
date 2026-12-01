//! Sentence and clause boundary detection for the semantic line breaks formatter.
//!
//! Ranks the places a line may break, from the end of a sentence down to a weak clause boundary,
//! tracks bracket, quote, and emphasis nesting so a break never lands inside a delimited span,
//! and decides whether two consecutive lines were wrapped in the middle of a clause.

use std::sync::LazyLock;

use super::options::FormatOptions;
use super::paragraph::HardBreak;
use super::rank::Rank;
use super::token::{Token, TokenKind, is_opener};
use super::tokenizer::{contains_word, is_abbreviation, is_trailing_closer, starts_markdown_structure};

/// Minimum number of words before a colon for the text to introduce what follows it.
///
/// A label of one or two words, such as "Note:" or "Legacy compatibility:",
/// reads as part of the first clause rather than as an introduction of its own,
/// so it stays on the line with the text it labels.
pub(super) const MIN_COLON_INTRODUCTION_WORDS: usize = 3;

/// Minimum number of tokens on a line before a missing terminal punctuation counts as a mid-clause break.
const MIN_TOKENS_FOR_MID_CLAUSE: usize = 3;

/// Longest clause word that the table can hold, which bounds the lowercasing buffer.
const MAX_CLAUSE_WORD: usize = 16;

/// Clause words that are the most preferred break points.
const CLAUSE_TIER_1: &[&str] = &["and"];

/// Coordinating conjunctions, preferred over punctuation.
const CLAUSE_TIER_2: &[&str] = &["but", "or", "nor", "yet", "so"];

/// Subordinating conjunctions and connectors, preferred after punctuation.
const CLAUSE_TIER_3: &[&str] = &[
    "because",
    "since",
    "although",
    "though",
    "while",
    "whereas",
    "if",
    "unless",
    "until",
    "without",
    "when",
    "whenever",
    "where",
    "after",
    "before",
    "rather",
    "instead",
    "except",
    "then",
    "otherwise",
    "however",
    "therefore",
    "thus",
    "e.g",
    "i.e",
];

/// Relative pronouns and weak connectors, the least preferred clause words.
const CLAUSE_TIER_4: &[&str] = &["which", "that", "as"];

/// Two word connectors, treated like tier 3, held as the pair of words they are compared against.
const CLAUSE_PAIRS: &[(&str, &str)] = &[
    ("for", "example"),
    ("such", "as"),
    ("as", "well as"),
    ("as", "long as"),
    ("as", "soon as"),
    ("as", "if"),
    ("as", "though"),
    ("in", "order to"),
];

/// Conjunctions that join two phrases as often as two clauses,
/// such as "the first input and the first output root".
pub(super) const PHRASE_CONJUNCTIONS: &[&str] = &["and", "or", "but", "nor"];

/// Words that clearly leave a clause unfinished when they end a line.
pub(super) const DANGLING_WORDS: &[&str] = &[
    "the", "a", "an", "of", "to", "in", "on", "for", "with", "by", "from", "at", "into", "and", "or", "but", "is",
    "are", "be", "was", "were", "that", "which", "this", "these", "those", "its", "their", "as", "not", "no", "any",
    "all", "each", "every", "same", "than", "very", "more", "most",
];

/// Clause words with their break quality, sorted by word.
///
/// The tier lists above stay the source of truth.
/// Sorting them into one table lets a lookup compare a word against a handful of candidates
/// instead of scanning every tier in turn, which is the hottest comparison in the formatter.
static CLAUSE_WORDS: LazyLock<Vec<(&'static str, Rank)>> = LazyLock::new(|| {
    let tiers = [
        (CLAUSE_TIER_1, Rank::ClauseTier1),
        (CLAUSE_TIER_2, Rank::ClauseTier2),
        (CLAUSE_TIER_3, Rank::ClauseTier3),
        (CLAUSE_TIER_4, Rank::ClauseTier4),
    ];
    let mut words: Vec<(&'static str, Rank)> = tiers
        .into_iter()
        .flat_map(|(list, rank)| list.iter().map(move |word| (*word, rank)))
        .collect();
    words.sort_unstable_by_key(|(word, _)| *word);
    words
});

/// A candidate break position between two tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Boundary {
    /// Index of the token that starts the new line.
    pub before: usize,
    /// Quality of the break.
    pub rank: Rank,
    /// Whether an ordinary word break may use this boundary as a last resort.
    pub word_fallback: bool,
}

/// A matched pair of brackets in a token sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BracketPair {
    /// Index of the token holding the opening bracket.
    pub open: usize,
    /// Index of the token holding the closing bracket.
    pub close: usize,
    /// Delimiter kind of the pair.
    pub kind: BracketKind,
}

/// One bracket or emphasis span boundary, at a token position, opening or closing the span.
#[derive(Debug, Clone, Copy)]
pub(super) struct SpanEvent {
    /// Index of the token the boundary sits at.
    position: usize,
    /// Whether the boundary opens the span, as opposed to closing it.
    opens: bool,
}

/// Collects the group opening and closing events of one token at the given position.
type EventCollector = fn(&Token, usize, &mut Vec<SpanEvent>);

/// Kind of bracket delimiter that opened a matched span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BracketKind {
    Parenthesis,
    Other,
}

/// Whether the token at `index` ends a sentence and the following token starts a new one.
#[must_use]
pub fn is_sentence_end(tokens: &[Token<'_>], index: usize, options: &FormatOptions) -> bool {
    let Some(token) = tokens.get(index) else {
        return false;
    };
    let Some(next) = tokens.get(index + 1) else {
        return false;
    };
    is_sentence_boundary(token, next, options)
}

/// Whether `token` ends a sentence that `next` continues after.
#[must_use]
pub fn is_sentence_boundary(token: &Token<'_>, next: &Token, options: &FormatOptions) -> bool {
    ends_sentence(token, options) && starts_sentence(next)
}

/// Whether the token ends a sentence, ignoring what follows it.
#[must_use]
pub fn ends_sentence(token: &Token<'_>, options: &FormatOptions) -> bool {
    if !token.ends_sentence_punctuation() {
        return false;
    }
    if token.trailing.contains("..") || token.trailing.contains('…') {
        return false;
    }
    if matches!(token.kind, TokenKind::Word | TokenKind::Path | TokenKind::Identifier) {
        if is_abbreviation(&token.core, options) {
            return false;
        }
        let mut core_chars = token.core.chars();
        if let (Some(first), None) = (core_chars.next(), core_chars.next())
            && first.is_uppercase()
        {
            return false;
        }
    }
    true
}

/// Rank of the clause word at `index`, or `None` when the token is not a clause starter.
#[must_use]
pub fn clause_rank(tokens: &[Token<'_>], index: usize, options: &FormatOptions) -> Option<Rank> {
    let token = tokens.get(index)?;
    if token.kind != TokenKind::Word {
        return None;
    }
    let word = token.core.as_ref();
    let pair_follows = |rest: &str| {
        rest.split(' ').enumerate().all(|(offset, part)| {
            tokens
                .get(index + 1 + offset)
                .is_some_and(|next| part.eq_ignore_ascii_case(&next.core))
        })
    };
    if CLAUSE_PAIRS
        .iter()
        .any(|(first, rest)| first.eq_ignore_ascii_case(word) && pair_follows(rest))
    {
        return Some(Rank::ClauseTier3);
    }
    if let Some(rank) = clause_word_rank(word) {
        return Some(rank);
    }
    options
        .clause_starters
        .iter()
        .any(|starter| starter.eq_ignore_ascii_case(word))
        .then_some(Rank::ClauseTier4)
}

/// Whether the break between two consecutive lines falls in the middle of a clause.
#[must_use]
pub fn is_mid_clause_break(
    line_a: &[Token<'_>],
    line_b: &[Token<'_>],
    hard_break: HardBreak,
    options: &FormatOptions,
) -> bool {
    if hard_break != HardBreak::None || line_a.len() < MIN_TOKENS_FOR_MID_CLAUSE {
        return false;
    }
    let (Some(last), Some(first)) = (line_a.last(), line_b.first()) else {
        return false;
    };
    if last.ends_sentence_punctuation()
        || last.ends_clause_punctuation()
        || last.ends_with_opener()
        || first.kind == TokenKind::Dash
    {
        return false;
    }
    if last.trailing.contains([')', ']', '"', '\'']) || first.leading.contains(['(', '[', '"', '\'']) {
        return false;
    }
    if let Some(rank) = clause_rank(line_b, 0, options) {
        // A relative pronoun or "as" with no comma before it may continue the phrase in front of it,
        // as in "the layers that changed".
        // Such a break only gives way to a comma or a sentence end earlier on the line,
        // and the reflow then keeps whichever of the two reads better.
        let weak = rank == Rank::ClauseTier4 && contains_word(CLAUSE_TIER_4, &first.core);
        if !weak || !has_punctuated_boundary(line_a, options) {
            return false;
        }
    }
    if first.characters().next_back() == Some(':') || starts_markdown_structure(first) {
        return false;
    }
    let last_is_dangling = last.kind == TokenKind::Word && contains_word(DANGLING_WORDS, &last.core);
    let first_is_uppercase = first.core.chars().next().is_some_and(char::is_uppercase);
    !(first_is_uppercase && !last_is_dangling && clause_rank(line_a, line_a.len() - 1, options).is_none())
}

/// Group nesting depth before each token, counting only the groups that are closed later.
///
/// A group that is never closed is ignored,
/// so a stray parenthesis or emphasis marker in prose does not make the rest of the text unbreakable.
///
/// Returns an empty vector when the tokens hold no groups, since every depth is then zero.
pub(super) fn token_depths(tokens: &[Token<'_>], collect: EventCollector) -> Vec<usize> {
    let mut events = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        collect(token, index, &mut events);
    }
    if events.is_empty() {
        return Vec::new();
    }
    matched_depths(&mut events, tokens.len())
}

/// Group nesting depth before each token reference, counting only the groups that are closed later.
///
/// Returns an empty vector when the tokens hold no groups, since every depth is then zero.
pub(super) fn token_depths_from_refs(tokens: &[&Token<'_>], collect: EventCollector) -> Vec<usize> {
    let mut events = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        collect(token, index, &mut events);
    }
    if events.is_empty() {
        return Vec::new();
    }
    matched_depths(&mut events, tokens.len())
}

/// Matched bracket pairs in a slice of tokens, ignoring stray openers and closers.
pub(super) fn matched_bracket_pairs(tokens: &[Token<'_>]) -> Vec<BracketPair> {
    let mut open_stack = Vec::new();
    let mut pairs = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        collect_bracket_pairs_for_token(token, index, &mut open_stack, &mut pairs);
    }
    pairs
}

/// Matched bracket pairs in a slice of token references, ignoring stray openers and closers.
pub(super) fn matched_bracket_pairs_from_refs(tokens: &[&Token<'_>]) -> Vec<BracketPair> {
    let mut open_stack = Vec::new();
    let mut pairs = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        collect_bracket_pairs_for_token(token, index, &mut open_stack, &mut pairs);
    }
    pairs
}

/// Nesting depth before each token position derived from a list of matched bracket pairs.
///
/// Returns an empty vector when no pair spans more than one token, since every depth is then zero.
pub(super) fn bracket_depths_from_pairs(pairs: &[BracketPair], count: usize) -> Vec<usize> {
    let mut deltas = vec![0isize; count + 1];
    let mut any_span = false;
    for pair in pairs {
        if pair.open < pair.close {
            any_span = true;
            if let Some(slot) = deltas.get_mut(pair.open + 1) {
                *slot += 1;
            }
            if let Some(slot) = deltas.get_mut(pair.close + 1) {
                *slot -= 1;
            }
        }
    }
    if !any_span {
        return Vec::new();
    }
    let mut depths = Vec::with_capacity(count + 1);
    let mut depth = 0isize;
    for delta in deltas {
        depth += delta;
        depths.push(usize::try_from(depth).unwrap_or_default());
    }
    depths
}

/// Whether each paragraph line ends inside a group that closes on a later line.
///
/// Returns an empty vector when the lines hold no groups.
pub(super) fn lines_ending_inside(line_tokens: &[Vec<Token<'_>>], collect: EventCollector) -> Vec<bool> {
    let mut events = Vec::new();
    for (index, tokens) in line_tokens.iter().enumerate() {
        for token in tokens {
            collect(token, index, &mut events);
        }
    }
    if events.is_empty() {
        return Vec::new();
    }
    matched_depths(&mut events, line_tokens.len())
        .into_iter()
        .skip(1)
        .map(|depth| depth > 0)
        .collect()
}

/// Whether each paragraph line ends inside a bracket pair that fits on one line and closes on a later line.
///
/// Parentheses wider than the line budget that would hold them on their own cannot stay on one line,
/// so a break inside them is judged by the clause boundaries around it instead of forcing a join.
pub(super) fn lines_ending_inside_fitting_brackets(
    line_tokens: &[Vec<Token<'_>>],
    first_budget: usize,
    rest_budget: usize,
) -> Vec<bool> {
    let total_tokens: usize = line_tokens.iter().map(Vec::len).sum();
    let mut widths = Vec::with_capacity(total_tokens + 1);
    let mut token_lines = Vec::with_capacity(total_tokens);
    widths.push(0);
    let mut running_width = 0;
    let mut flat_index = 0;
    let mut open_stack = Vec::new();
    let mut pairs = Vec::new();
    for (line_index, tokens) in line_tokens.iter().enumerate() {
        for token in tokens {
            if flat_index > 0 {
                running_width += 1;
            }
            running_width += token.width();
            widths.push(running_width);
            token_lines.push(line_index);
            collect_bracket_pairs_for_token(token, flat_index, &mut open_stack, &mut pairs);
            flat_index += 1;
        }
    }
    if pairs.is_empty() {
        return Vec::new();
    }
    let mut deltas = vec![0isize; line_tokens.len() + 1];
    let mut any_spans_lines = false;
    for pair in pairs {
        if is_oversized_parenthesis(pair, &widths, first_budget, rest_budget) {
            continue;
        }
        let open_line = token_lines.get(pair.open).copied().unwrap_or_default();
        let close_line = token_lines.get(pair.close).copied().unwrap_or_default();
        if open_line < close_line {
            any_spans_lines = true;
            if let Some(slot) = deltas.get_mut(open_line) {
                *slot += 1;
            }
            if let Some(slot) = deltas.get_mut(close_line) {
                *slot -= 1;
            }
        }
    }
    if !any_spans_lines {
        return Vec::new();
    }
    let mut ending_inside = Vec::with_capacity(line_tokens.len());
    let mut depth = 0isize;
    for delta in deltas.into_iter().take(line_tokens.len()) {
        depth += delta;
        ending_inside.push(depth > 0);
    }
    ending_inside
}

/// Append the bracket characters of the token as span events.
///
/// Brackets are ASCII, so the parts are scanned as bytes to avoid decoding every character.
/// The inner text of an atom is skipped, so a bracket in a code span or a link does not count.
pub(super) fn collect_bracket_events(token: &Token<'_>, position: usize, events: &mut Vec<SpanEvent>) {
    let core = if token.is_atom() { "" } else { token.core.as_ref() };
    for part in [token.leading.as_ref(), core, token.trailing.as_ref()] {
        for byte in part.bytes() {
            match byte {
                b'(' | b'[' | b'{' => events.push(SpanEvent { position, opens: true }),
                b')' | b']' | b'}' => events.push(SpanEvent { position, opens: false }),
                _ => {}
            }
        }
    }
}

/// Append the emphasis span events of the token as span events.
///
/// A token that carries both of its own markers, such as `*strong*`, delimits no span past itself.
/// Delimited text is skipped, so a marker inside a code span, a link, or a URL does not count.
/// Other kinds are read as prose, since `_italic` looks the same as an identifier on its own.
pub(super) fn collect_emphasis_events(token: &Token<'_>, position: usize, events: &mut Vec<SpanEvent>) {
    if is_delimited(token.kind) || !holds_emphasis_marker(token) {
        return;
    }
    let (opening, open_marker) = emphasis_run(
        token
            .leading
            .chars()
            .chain(token.core.chars())
            .chain(token.trailing.chars()),
    );
    let (closing, close_marker) = emphasis_run(
        token
            .trailing
            .chars()
            .rev()
            .chain(token.core.chars().rev())
            .chain(token.leading.chars().rev()),
    );
    // A single tilde delimits nothing, unlike a single asterisk or underscore,
    // so a home directory such as `~/.config` never opens a span.
    let opening = if open_marker == '~' && opening < 2 { 0 } else { opening };
    let closing = if close_marker == '~' && closing < 2 { 0 } else { closing };
    if opening > 0 && closing > 0 && open_marker == close_marker {
        return;
    }
    if opening > 0 {
        events.push(SpanEvent { position, opens: true });
    }
    if closing > 0 {
        events.push(SpanEvent { position, opens: false });
    }
}

/// Append the quote span events of the token as span events.
///
/// A straight or curly quote mark is the same symbol whether it opens or closes a quoted phrase,
/// so its role is read from where it sits on the token instead of which character it is:
/// a leading quote attaches to the word it opens, a trailing quote attaches to the word it closes,
/// the same way `"hello` and `world"` peel their quote onto the word they sit against.
/// The inner text of an atom is skipped, so a quote in a code span or a URL does not count.
pub(super) fn collect_quote_events(token: &Token<'_>, position: usize, events: &mut Vec<SpanEvent>) {
    if is_delimited(token.kind) {
        return;
    }
    if token.leading.contains(['"', '\'', '“', '‘', '«']) {
        events.push(SpanEvent { position, opens: true });
    }
    if token.trailing.contains(['"', '\'', '”', '’', '»']) {
        events.push(SpanEvent { position, opens: false });
    }
}

/// Find all break candidates between the tokens, ranked by quality.
#[must_use]
pub fn find_boundaries(tokens: &[Token<'_>], options: &FormatOptions) -> Vec<Boundary> {
    let depths = token_depths(tokens, collect_bracket_events);
    find_boundaries_with_depths(tokens, options, &depths)
}

/// Find all break candidates between the tokens, unlocking parentheses wider than their line budget.
///
/// A parenthetical that fits on a line of its own stays protected so a break never splits it.
/// One wider than the budget cannot sit intact on any line,
/// so its own outer brackets are skipped while inner fitting brackets, quotes, and emphasis stay protected.
pub(super) fn find_boundaries_in_budget(
    tokens: &[Token<'_>],
    options: &FormatOptions,
    widths: &[usize],
    first_budget: usize,
    rest_budget: usize,
) -> Vec<Boundary> {
    let pairs = matched_bracket_pairs(tokens);
    let depths = if pairs.is_empty() {
        Vec::new()
    } else {
        let fitting: Vec<BracketPair> = pairs
            .into_iter()
            .filter(|pair| !is_oversized_parenthesis(*pair, widths, first_budget, rest_budget))
            .collect();
        bracket_depths_from_pairs(&fitting, tokens.len())
    };
    find_boundaries_with_depths(tokens, options, &depths)
}

/// Find all break candidates using precomputed bracket nesting depths.
fn find_boundaries_with_depths(tokens: &[Token<'_>], options: &FormatOptions, depths: &[usize]) -> Vec<Boundary> {
    let mut boundaries = Vec::new();
    let emphasis = token_depths(tokens, collect_emphasis_events);
    let quotes = token_depths(tokens, collect_quote_events);
    // The rank of the token before the boundary is the rank the previous boundary looked up,
    // so carrying it over halves the number of clause lookups.
    let mut previous_clause = clause_rank(tokens, 0, options);
    for index in 1..tokens.len() {
        let current_clause = clause_rank(tokens, index, options);
        let (Some(previous), Some(current)) = (tokens.get(index - 1), tokens.get(index)) else {
            continue;
        };
        let depth = depths.get(index).copied().unwrap_or_default()
            + emphasis.get(index).copied().unwrap_or_default()
            + quotes.get(index).copied().unwrap_or_default();
        if starts_markdown_structure(current) {
            previous_clause = current_clause;
            continue;
        }
        let clause = if index >= 2 && previous_clause.is_none() {
            current_clause
        } else {
            None
        };
        previous_clause = current_clause;
        let mut rank = if previous.force_break_after {
            Rank::Forced
        } else if is_sentence_end(tokens, index - 1, options) {
            Rank::Sentence
        } else if previous.trailing.contains(':') {
            Rank::Colon
        } else if previous.ends_clause_punctuation() {
            clause.map_or(Rank::Punctuation, |clause| clause.max(Rank::Punctuation))
        } else {
            clause.unwrap_or(Rank::Word)
        };
        let protected = depth > 0 || touches_dash(previous, current);
        if protected {
            // Text inside brackets, quotes, or emphasis markers belongs together,
            // so a break there is a last resort.
            // A dash that was kept would be left dangling at the end of a line,
            // or read as a list marker at the start of the next one.
            rank = Rank::Word;
        } else if rank == Rank::Word {
            let closes_group =
                previous.trailing.contains([')', ']', '}', '"', '\'']) || previous.kind == TokenKind::Link;
            let opens_group = current.leading.contains(['(', '[', '{', '"', '\'']) || current.kind == TokenKind::Link;
            if closes_group || opens_group {
                rank = Rank::ClauseTier4;
            }
        }
        boundaries.push(Boundary {
            before: index,
            rank,
            word_fallback: rank == Rank::Word && !protected,
        });
    }
    boundaries
}

/// Record bracket openers and match closers for one token into `open_stack` and `pairs`.
fn collect_bracket_pairs_for_token(
    token: &Token<'_>,
    position: usize,
    open_stack: &mut Vec<(usize, BracketKind)>,
    pairs: &mut Vec<BracketPair>,
) {
    let core = if token.is_atom() { "" } else { token.core.as_ref() };
    for part in [token.leading.as_ref(), core, token.trailing.as_ref()] {
        for byte in part.bytes() {
            match byte {
                b'(' => open_stack.push((position, BracketKind::Parenthesis)),
                b'[' | b'{' => open_stack.push((position, BracketKind::Other)),
                b')' | b']' | b'}' => {
                    if let Some((open, open_kind)) = open_stack.pop() {
                        let kind = if byte == b')' && open_kind == BracketKind::Parenthesis {
                            BracketKind::Parenthesis
                        } else {
                            BracketKind::Other
                        };
                        pairs.push(BracketPair {
                            open,
                            close: position,
                            kind,
                        });
                    }
                }
                _ => {}
            }
        }
    }
}

/// Whether a matched parenthesis pair is wider than the line budget that would hold it on its own.
fn is_oversized_parenthesis(pair: BracketPair, widths: &[usize], first_budget: usize, rest_budget: usize) -> bool {
    if pair.kind != BracketKind::Parenthesis || pair.open >= pair.close {
        return false;
    }
    let span_budget = if pair.open == 0 { first_budget } else { rest_budget };
    let head = widths.get(pair.open).copied().unwrap_or_default();
    let tail = widths.get(pair.close + 1).copied().unwrap_or_default();
    let width = tail.saturating_sub(head).saturating_sub(usize::from(pair.open > 0));
    width > span_budget
}

/// Whether a line could break after a comma, a colon, or a sentence end somewhere within it.
///
/// Punctuation inside brackets, quotes, or emphasis does not count,
/// since a break there is only a last resort.
fn has_punctuated_boundary(tokens: &[Token<'_>], options: &FormatOptions) -> bool {
    find_boundaries(tokens, options).iter().any(|boundary| {
        boundary.rank > Rank::Word
            && boundary
                .before
                .checked_sub(1)
                .and_then(|index| tokens.get(index))
                .is_some_and(|token| token.ends_clause_punctuation() || token.ends_sentence_punctuation())
    })
}

/// Whether the boundary between the two tokens sits next to a dash that was not rewritten.
fn touches_dash(previous: &Token, current: &Token) -> bool {
    previous.kind == TokenKind::Dash || current.kind == TokenKind::Dash || previous.trailing.ends_with(['—', '–'])
}

/// Nesting depth before each position, counting only the events that pair up.
///
/// The result holds one entry more than `count`,
/// so the entry after the last position gives the depth the positions end at.
fn matched_depths(events: &mut Vec<SpanEvent>, count: usize) -> Vec<usize> {
    retain_matched_events(events);

    let mut depths = Vec::with_capacity(count + 1);
    let mut depth = 0usize;
    let mut next = 0;
    for index in 0..=count {
        depths.push(depth);
        while let Some(&event) = events.get(next) {
            if event.position != index {
                break;
            }
            depth = if event.opens {
                depth + 1
            } else {
                depth.saturating_sub(1)
            };
            next += 1;
        }
    }
    depths
}

/// Rank of a clause word in the table, ignoring ASCII case.
///
/// A word longer than every clause word cannot be one, so it is rejected on its length alone.
fn clause_word_rank(word: &str) -> Option<Rank> {
    let bytes = word.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_CLAUSE_WORD {
        return None;
    }
    let mut lowercase = [0u8; MAX_CLAUSE_WORD];
    for (slot, byte) in lowercase.iter_mut().zip(bytes) {
        *slot = byte.to_ascii_lowercase();
    }
    let key = lowercase.get(..bytes.len())?;
    let index = CLAUSE_WORDS
        .binary_search_by(|(candidate, _)| candidate.as_bytes().cmp(key))
        .ok()?;
    CLAUSE_WORDS.get(index).map(|(_, rank)| *rank)
}

/// Drop the events of groups that are never opened or never closed.
fn retain_matched_events(events: &mut Vec<SpanEvent>) {
    let mut matched = vec![false; events.len()];
    let mut open_events: Vec<usize> = Vec::new();
    for (index, event) in events.iter().enumerate() {
        if event.opens {
            open_events.push(index);
        } else if let Some(open) = open_events.pop() {
            if let Some(slot) = matched.get_mut(open) {
                *slot = true;
            }
            if let Some(slot) = matched.get_mut(index) {
                *slot = true;
            }
        }
    }
    let mut matched = matched.into_iter();
    events.retain(|_| matched.next().unwrap_or(false));
}

/// Length of the emphasis marker run the characters start with, and the marker character.
///
/// Punctuation around the run is skipped, so `(**bold` reads as a run of two and `words*,` as a run of one.
/// Text has to follow the run for it to delimit a span,
/// so a token made only of markers, such as the multiplication sign in `a * b`, gives a length of zero.
fn emphasis_run(characters: impl Iterator<Item = char>) -> (usize, char) {
    let mut marker = '\0';
    let mut run = 0usize;
    for character in characters {
        if run == 0 {
            if is_emphasis_marker(character) {
                marker = character;
                run = 1;
            } else if !is_opener(character) && !is_trailing_closer(character) {
                return (0, '\0');
            }
        } else if character == marker {
            run += 1;
        } else {
            return (run, marker);
        }
    }
    (0, '\0')
}

/// Whether the token can start a new sentence.
fn starts_sentence(token: &Token<'_>) -> bool {
    if matches!(
        token.kind,
        TokenKind::Code | TokenKind::Link | TokenKind::Url | TokenKind::Html
    ) {
        return true;
    }
    token.first_char().is_some_and(|first| {
        first.is_uppercase()
            || first.is_ascii_digit()
            || matches!(first, '"' | '“' | '\'' | '‘' | '«' | '(' | '[' | '*' | '_')
    })
}

/// Whether any part of the token holds a marker character at all.
///
/// A run has to start from a marker, so a token without one delimits nothing,
/// and most words in prose hold none.
fn holds_emphasis_marker(token: &Token<'_>) -> bool {
    [
        token.leading.as_bytes(),
        token.core.as_bytes(),
        token.trailing.as_bytes(),
    ]
    .iter()
    .any(|part| part.iter().any(|byte| matches!(byte, b'*' | b'_' | b'~')))
}

/// Whether the character marks emphasis or strikethrough in Markdown.
const fn is_emphasis_marker(character: char) -> bool {
    matches!(character, '*' | '_' | '~')
}

/// Whether the token is delimited text whose inner characters are literal.
const fn is_delimited(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Code | TokenKind::Link | TokenKind::Html | TokenKind::Url
    )
}

#[cfg(test)]
mod test_sentence_end {
    use super::*;
    use crate::test_helpers::*;

    #[test]
    fn a_non_ascii_abbreviation_does_not_end_a_sentence() {
        let options = FormatOptions {
            abbreviations: vec!["esim.".to_string()],
            ..FormatOptions::default()
        };
        let tokens = tokens("katso esim. tätä kohtaa");
        assert!(is_abbreviation("esim", &options));
        assert!(!is_abbreviation("tätä", &options));
        assert!(!is_sentence_end(&tokens, 1, &options));
    }

    #[test]
    fn an_index_past_the_tokens_ends_no_sentence() {
        let options = FormatOptions::default();
        let tokens = tokens("one sentence.");
        assert!(!is_sentence_end(&tokens, tokens.len(), &options));
        assert!(!is_sentence_end(&tokens, tokens.len() - 1, &options));
        assert!(!is_sentence_end(&[], 0, &options));
    }

    fn is_end(text: &str, index: usize) -> bool {
        is_sentence_end(&tokens(text), index, &FormatOptions::default())
    }

    #[test]
    fn detects_period_followed_by_capital() {
        assert!(is_end("Foo bar. Baz", 1));
        assert!(is_end("Bump to 1.2.3. Then", 2));
        assert!(is_end("Done. `foo` runs", 0));
        assert!(is_end("Really? (Yes)", 0));
        assert!(is_end("Done.) Next", 0));
    }

    #[test]
    fn ignores_abbreviations_ellipses_initials_and_lowercase() {
        assert!(!is_end("Use e.g. this", 1));
        assert!(!is_end("Use etc. This", 1));
        assert!(!is_end("Wait... Then", 0));
        assert!(!is_end("foo. bar", 0));
        assert!(!is_end("A. Smith wrote", 0));
        assert!(!is_end("last word.", 1));
    }
}

#[cfg(test)]
mod test_boundaries {
    use super::super::tokenizer::tokenize_line;
    use super::*;
    use crate::options::RuleSet;
    use crate::test_helpers::*;

    #[test]
    fn the_clause_table_holds_every_tier_word() {
        let tiers = [
            (CLAUSE_TIER_1, Rank::ClauseTier1),
            (CLAUSE_TIER_2, Rank::ClauseTier2),
            (CLAUSE_TIER_3, Rank::ClauseTier3),
            (CLAUSE_TIER_4, Rank::ClauseTier4),
        ];
        let mut count = 0;
        for (list, rank) in tiers {
            for word in list {
                assert_eq!(clause_word_rank(word), Some(rank), "{word}");
                assert_eq!(clause_word_rank(&word.to_uppercase()), Some(rank), "{word}");
                count += 1;
            }
        }
        assert_eq!(CLAUSE_WORDS.len(), count);
        assert!(
            CLAUSE_WORDS.windows(2).all(|pair| pair[0].0 <= pair[1].0),
            "the table has to stay sorted for the binary search"
        );
        assert_eq!(clause_word_rank(""), None);
        assert_eq!(clause_word_rank("header"), None);
        assert_eq!(
            clause_word_rank("a word that is far too long to be a clause word"),
            None
        );
    }

    #[test]
    fn a_connector_of_several_words_is_matched_word_by_word() {
        assert_eq!(
            rank_before("keep the input as well as the output", 3),
            Some(Rank::ClauseTier3)
        );
        assert_eq!(
            rank_before("sort the list in order to search it", 3),
            Some(Rank::ClauseTier3)
        );
        assert_eq!(rank_before("sort the list in order", 3), Some(Rank::Word));
        assert_eq!(rank_before("the same as well", 2), Some(Rank::ClauseTier4));
    }

    #[test]
    fn emphasis_spans_hold_together() {
        assert_eq!(rank_before("read the **bold text here** now", 3), Some(Rank::Word));
        assert_eq!(rank_before("read the _two words_ now", 3), Some(Rank::Word));
        assert_eq!(rank_before("read the **bold, text here** now", 3), Some(Rank::Word));
        // The first word of the span looks like an identifier on its own, but the markers pair up.
        assert_eq!(rank_before("use _an italic phrase_ in prose", 2), Some(Rank::Word));
        assert_eq!(rank_before("use _an italic phrase_ in prose", 3), Some(Rank::Word));
        assert_eq!(rank_before("drop ~~two struck words~~ now", 3), Some(Rank::Word));
    }

    #[test]
    fn a_single_tilde_opens_no_span() {
        assert_eq!(
            rank_before("copy ~/.config and ~/.cache, and more", 4),
            Some(Rank::ClauseTier1)
        );
    }

    #[test]
    fn a_break_is_allowed_around_an_emphasis_span() {
        assert_eq!(rank_before("a, **bold text** b", 1), Some(Rank::Punctuation));
        assert_eq!(rank_before("**bold text**, and b", 2), Some(Rank::ClauseTier1));
    }

    #[test]
    fn an_unpaired_marker_leaves_the_text_breakable() {
        assert_eq!(rank_before("a _private value, and b", 3), Some(Rank::ClauseTier1));
        assert_eq!(rank_before("the total is a * b, and more", 6), Some(Rank::ClauseTier1));
        assert_eq!(
            rank_before("call snake_case_name, and more", 2),
            Some(Rank::ClauseTier1)
        );
    }

    #[test]
    fn a_marker_inside_an_atom_opens_no_span() {
        assert_eq!(rank_before("run `a_b c_d` here, and more", 3), Some(Rank::ClauseTier1));
    }

    #[test]
    fn no_line_ends_with_a_kept_dash() {
        let options = FormatOptions {
            rules: RuleSet {
                em_dash: false,
                ..RuleSet::ALL
            },
            ..FormatOptions::default()
        };
        let tokens = tokenize_line("the value — a plain integer", 0, false);
        let boundaries = find_boundaries(&tokens, &options);
        // A lone dash never starts a line, so the only boundary beside it is the one after it.
        let beside: Vec<(usize, Rank)> = boundaries
            .iter()
            .filter(|boundary| (2..=3).contains(&boundary.before))
            .map(|boundary| (boundary.before, boundary.rank))
            .collect();
        assert_eq!(beside, vec![(3, Rank::Word)]);
    }

    #[test]
    fn ranks_punctuation_and_clause_words() {
        assert_eq!(rank_before("a, b and c", 1), Some(Rank::Punctuation));
        assert_eq!(rank_before("a b: c", 2), Some(Rank::Colon));
        assert_eq!(rank_before("a b: and c", 2), Some(Rank::Colon));
        assert_eq!(rank_before("a, b and c", 2), Some(Rank::ClauseTier1));
        assert_eq!(rank_before("a b, and c", 2), Some(Rank::ClauseTier1));
        assert_eq!(rank_before("a b but c", 2), Some(Rank::ClauseTier2));
        assert_eq!(rank_before("a b because c", 2), Some(Rank::ClauseTier3));
        assert_eq!(rank_before("a b which c", 2), Some(Rank::ClauseTier4));
        assert_eq!(rank_before("a b for example c", 2), Some(Rank::ClauseTier3));
        assert_eq!(rank_before("First one. Second", 2), Some(Rank::Sentence));
        assert_eq!(rank_before("a b c d", 2), Some(Rank::Word));
    }

    #[test]
    fn colons_inside_atoms_and_brackets_are_not_preferred_boundaries() {
        assert_eq!(rank_before("x y (label: value) z", 3), Some(Rank::Word));
        assert_eq!(rank_before("x y `label: value` z", 3), Some(Rank::Word));
        assert_eq!(rank_before("x y https://example.com z", 3), Some(Rank::Word));
        assert_eq!(rank_before("x y module::item z", 3), Some(Rank::Word));
    }

    #[test]
    fn only_first_word_of_a_clause_run_is_a_candidate() {
        assert_eq!(rank_before("x y, and then z", 2), Some(Rank::ClauseTier1));
        assert_eq!(rank_before("x y, and then z", 3), Some(Rank::Word));
    }

    #[test]
    fn never_breaks_off_a_single_first_token() {
        assert_eq!(rank_before("x and y", 1), Some(Rank::Word));
    }

    #[test]
    fn demotes_candidates_inside_brackets_and_ranks_bracket_edges() {
        assert_eq!(rank_before("x y (a, b or c) z", 3), Some(Rank::Word));
        assert_eq!(rank_before("x y (a, b or c) z", 4), Some(Rank::Word));
        assert_eq!(rank_before("x y (a, b or c) z", 2), Some(Rank::ClauseTier4));
        assert_eq!(rank_before("x y (a, b or c) z", 6), Some(Rank::ClauseTier4));
    }

    #[test]
    fn ranks_markdown_link_edges_as_group_boundaries() {
        let text = "read the [Architecture Guide](docs/guide.pdf) today";
        assert_eq!(rank_before(text, 2), Some(Rank::ClauseTier4));
        assert_eq!(rank_before(text, 3), Some(Rank::ClauseTier4));
    }

    #[test]
    fn word_fallbacks_exclude_protected_group_contents() {
        let options = FormatOptions::default();
        let plain = find_boundaries(&tokens("alpha beta gamma"), &options);
        assert!(plain.iter().all(|boundary| boundary.word_fallback));

        let grouped = find_boundaries(&tokens("alpha (beta gamma) delta"), &options);
        let inside = grouped
            .iter()
            .find(|boundary| boundary.before == 2)
            .expect("the protected word boundary should still be ranked");
        assert_eq!(inside.rank, Rank::Word);
        assert!(!inside.word_fallback);
    }

    #[test]
    fn skips_candidates_that_would_start_markdown_structure() {
        assert_eq!(rank_before("a b - c", 2), None);
        assert_eq!(rank_before("a b 1. c", 2), None);
        assert_eq!(rank_before("a b #tag c", 2), None);
    }

    #[test]
    fn extra_clause_starters_from_options_rank_lowest() {
        let options = FormatOptions {
            clause_starters: vec!["meanwhile".to_string()],
            ..FormatOptions::default()
        };
        let boundaries = find_boundaries(&tokens("a b meanwhile c"), &options);
        assert_eq!(boundaries[1].rank, Rank::ClauseTier4);
    }
}

#[cfg(test)]
mod test_brackets {
    use super::super::reflow::reflow_paragraph;
    use super::super::violation::{Violation, ViolationKind};
    use super::*;
    use crate::test_helpers::*;

    #[test]
    fn a_break_inside_brackets_is_joined() {
        let lines = [
            "The query compiler only handles primitives (string, number,",
            "boolean, null, Date, Buffer). Arrays are passed through unchanged.",
        ];
        let outcome = reflow_paragraph(&paragraph(&lines, "// "), &FormatOptions::with_width(120), true);
        assert_eq!(
            outcome.lines,
            Some(vec![
                "The query compiler only handles primitives (string, number, boolean, null, Date, Buffer).".to_string(),
                "Arrays are passed through unchanged.".to_string(),
            ])
        );
        assert_eq!(summary(&outcome), vec![(ViolationKind::MidClauseBreak, true)]);
        assert!(
            outcome
                .violations
                .iter()
                .any(|violation| violation.message == "line breaks inside brackets")
        );
    }

    #[test]
    fn a_parenthetical_that_does_not_fit_gets_its_own_line() {
        let lines = [concat!(
            "The resolver walks up the directory tree (it reads .editorconfig, rustfmt.toml, ",
            "pyproject.toml, setup.cfg and .clang-format in that order) and caches the result."
        )];
        let outcome = reflow_paragraph(&paragraph(&lines, "// "), &FormatOptions::with_width(120), true);
        assert_eq!(
            outcome.lines,
            Some(vec![
                "The resolver walks up the directory tree".to_string(),
                "(it reads .editorconfig, rustfmt.toml, pyproject.toml, setup.cfg and .clang-format in that order)"
                    .to_string(),
                "and caches the result.".to_string(),
            ]),
            "the parenthetical should stay on one line"
        );
    }

    #[test]
    fn no_break_is_made_inside_brackets() {
        let lines = ["one two three four (alpha, beta or gamma) five six seven eight nine ten"];
        let outcome = reflow_paragraph(&paragraph(&lines, ""), &FormatOptions::with_width(40), true);
        let reflowed = outcome.lines.expect("the line should be reflowed");
        for line in &reflowed {
            assert_eq!(
                line.matches('(').count(),
                line.matches(')').count(),
                "a bracket was left open in {line:?} of {reflowed:?}"
            );
        }
    }

    #[test]
    fn a_sentence_end_inside_brackets_is_not_a_break_point() {
        assert_eq!(rank_before("x y (a. B c) z", 3), Some(Rank::Word));
    }

    #[test]
    fn an_unclosed_bracket_does_not_block_breaks_after_it() {
        let text = "the smiley :-) and a stray ( opening bracket that keeps going on and on and on until the end";
        let outcome = reflow(&[text], 40);
        let reflowed = outcome.lines.expect("the line should still be reflowed");
        assert!(
            reflowed.len() > 1,
            "a stray bracket must not block breaking: {reflowed:?}"
        );
    }

    #[test]
    fn brackets_inside_a_code_span_are_ignored() {
        let lines = [
            "Call `foo(bar` with the flag and then read the result",
            "from the buffer that the call returns.",
        ];
        let outcome = reflow_paragraph(&paragraph(&lines, "// "), &FormatOptions::with_width(120), true);
        assert_eq!(
            outcome.lines,
            Some(vec![
                "Call `foo(bar` with the flag and then read the result from the buffer that the call returns."
                    .to_string()
            ])
        );
    }

    #[test]
    fn a_hard_break_inside_brackets_is_kept() {
        let mut paragraph = paragraph(&["text with (an open bracket", "and the rest) after it"], "");
        paragraph.hard_breaks = vec![HardBreak::Spaces, HardBreak::None];
        let outcome = reflow_paragraph(&paragraph, &FormatOptions::with_width(120), true);
        assert_eq!(outcome.lines, None);
        assert_eq!(outcome.violations, [] as [Violation; 0]);
    }

    #[test]
    fn nested_brackets_are_tracked() {
        assert_eq!(rank_before("x y (a [b, c] d) z", 4), Some(Rank::Word));
        assert_eq!(rank_before("x y (a [b, c] d) z", 2), Some(Rank::ClauseTier4));
    }

    #[test]
    fn a_colon_inside_curly_brackets_is_not_a_break_point() {
        assert_eq!(rank_before("x y {@code mobile: deleteFile} z", 3), Some(Rank::Word));
    }

    #[test]
    fn no_break_is_made_inside_curly_brackets() {
        let lines = ["one two three four {alpha, beta or gamma} five six seven eight nine ten"];
        let outcome = reflow_paragraph(&paragraph(&lines, ""), &FormatOptions::with_width(40), true);
        let reflowed = outcome.lines.expect("the line should be reflowed");
        for line in &reflowed {
            assert_eq!(
                line.matches('{').count(),
                line.matches('}').count(),
                "a curly bracket was left open in {line:?} of {reflowed:?}"
            );
        }
    }

    #[test]
    fn an_oversized_parenthetical_breaks_at_its_clause_boundaries() {
        let lines = [
            "(both environments target the dev service and read `SERVICE_ADMIN_AUTH_TOKEN_VAL` from Secret Store `latest` at container revision startup).",
        ];
        let options = FormatOptions::with_width(120);
        let outcome = reflow_paragraph(&paragraph(&lines, "      "), &options, true);
        let expected = vec![
            "(both environments target the dev service".to_string(),
            "and read `SERVICE_ADMIN_AUTH_TOKEN_VAL` from Secret Store `latest` at container revision startup)."
                .to_string(),
        ];
        assert_eq!(outcome.lines, Some(expected.clone()));
        assert_eq!(summary(&outcome), vec![(ViolationKind::LineTooLong, true)]);

        let second_refs: Vec<&str> = expected.iter().map(String::as_str).collect();
        let second = reflow_paragraph(&paragraph(&second_refs, "      "), &options, true);
        assert_eq!(second.lines, None);
        assert!(second.violations.is_empty(), "{:?}", second.violations);
    }

    #[test]
    fn fitting_inner_brackets_stay_protected_inside_an_oversized_parenthetical() {
        let lines = [
            "(the outer parenthetical holds (alpha, beta, or gamma) and continues far beyond the configured line width limit).",
        ];
        let options = FormatOptions::with_width(70);
        let outcome = reflow_paragraph(&paragraph(&lines, ""), &options, true);
        let reflowed = outcome.lines.expect("the oversized parenthetical should break");
        assert!(
            reflowed.iter().any(|line| line.contains("(alpha, beta, or gamma)")),
            "the fitting inner parenthetical must stay intact: {reflowed:?}"
        );
    }

    #[test]
    fn a_break_before_a_long_markdown_link_is_accepted() {
        let lines = [
            "This document summarizes the transport architecture proposal",
            "[Transport Proxy Architecture Guide](docs/proxy-design-v2.pdf), dated 17 November 2026.",
        ];
        let options = FormatOptions::with_width(120);
        let outcome = reflow_paragraph(&paragraph(&lines, ""), &options, true);
        assert_eq!(outcome.lines, None);
        assert!(outcome.violations.is_empty(), "{:?}", outcome.violations);

        let joined = [format!("{} {}", lines[0], lines[1])];
        let joined_refs = [joined[0].as_str()];
        let from_single = reflow_paragraph(&paragraph(&joined_refs, ""), &options, true);
        assert_eq!(
            from_single.lines,
            Some(lines.iter().map(|line| (*line).to_string()).collect())
        );
    }
}

#[cfg(test)]
mod test_quotes {
    use super::super::reflow::reflow_paragraph;
    use super::*;
    use crate::test_helpers::*;

    #[test]
    fn demotes_candidates_inside_quotes_and_ranks_quote_edges() {
        assert_eq!(rank_before("x y \"a, b or c\" z", 3), Some(Rank::Word));
        assert_eq!(rank_before("x y \"a, b or c\" z", 4), Some(Rank::Word));
        assert_eq!(rank_before("x y \"a, b or c\" z", 2), Some(Rank::ClauseTier4));
        assert_eq!(rank_before("x y \"a, b or c\" z", 6), Some(Rank::ClauseTier4));
        for (open, close) in [('“', '”'), ('‘', '’'), ('«', '»')] {
            let text = format!("x y {open}a, b or c{close} z");
            assert_eq!(rank_before(&text, 3), Some(Rank::Word), "{text}");
            assert_eq!(rank_before(&text, 4), Some(Rank::Word), "{text}");
        }
    }

    #[test]
    fn a_single_quoted_word_opens_no_lasting_span() {
        // The leading and trailing quote of a one word phrase sit on the same token,
        // so the phrase does not hold the next word's boundary together with it.
        assert_eq!(rank_before("x \"y\", and z", 2), Some(Rank::ClauseTier1));
    }

    #[test]
    fn a_quoted_phrase_that_does_not_fit_stays_on_one_line() {
        let lines = [concat!(
            "Something like \"a long quoted phrase that must not be split across two ",
            "separate lines\" here."
        )];
        let outcome = reflow_paragraph(&paragraph(&lines, "/// "), &FormatOptions::with_width(60), true);
        assert_eq!(
            outcome.lines,
            Some(vec![
                "Something like".to_string(),
                "\"a long quoted phrase that must not be split across two separate lines\"".to_string(),
                "here.".to_string(),
            ]),
            "the quoted phrase should stay on one line"
        );
    }

    #[test]
    fn no_break_is_made_inside_quotes() {
        let lines = ["one two three four \"alpha, beta or gamma\" five six seven eight nine ten"];
        let outcome = reflow_paragraph(&paragraph(&lines, ""), &FormatOptions::with_width(40), true);
        let reflowed = outcome.lines.expect("the line should be reflowed");
        for line in &reflowed {
            assert_eq!(
                line.matches('"').count() % 2,
                0,
                "a quote was left open in {line:?} of {reflowed:?}"
            );
        }
    }

    #[test]
    fn an_unclosed_quote_does_not_block_breaks_after_it() {
        let text = "the file has a stray \" opening quote that keeps going on and on and on until the end";
        let outcome = reflow(&[text], 40);
        let reflowed = outcome.lines.expect("the line should still be reflowed");
        assert!(
            reflowed.len() > 1,
            "a stray quote must not block breaking: {reflowed:?}"
        );
    }

    #[test]
    fn a_semicolon_inside_quotes_is_not_a_break_point() {
        assert_eq!(rank_before("x y \"a; b or c\" z", 3), Some(Rank::Word));
    }
}

#[cfg(test)]
mod test_mid_clause_break {
    use super::*;

    use crate::test_helpers::*;

    fn mid(line_a: &str, line_b: &str) -> bool {
        is_mid_clause_break(
            &tokens(line_a),
            &tokens(line_b),
            HardBreak::None,
            &FormatOptions::default(),
        )
    }

    #[test]
    fn flags_plain_word_breaks() {
        assert!(mid("the quick brown", "fox jumps"));
        assert!(mid("this works well and", "it works too"));
        assert!(mid("according to the", "RFC document"));
        assert!(mid("stored on `FilteredParts`", "to avoid work"));
    }

    #[test]
    fn accepts_semantic_boundaries() {
        assert!(!mid("the fox jumps.", "Over the dog"));
        assert!(!mid("first a, second b,", "third c"));
        assert!(!mid("we do this here", "because it works"));
        assert!(!mid("we do this here", "e.g. like this"));
        assert!(!mid("the values (see below)", "are sorted"));
        assert!(!mid("the values are sorted", "(see below)"));
        assert!(!mid("the header is read:", "size in bytes"));
        assert!(!mid("the input is kept", "as well as the output"));
        assert!(!mid("the layers changed,", "which is why they rebuild"));
    }

    #[test]
    fn a_next_line_starting_with_a_colon_label_or_markdown_structure_is_accepted() {
        assert!(!mid("we read the quick", "header: then the body"));
        assert!(mid("we read the quick", "**header:** then the body"));
        assert!(!mid("we read the quick", "- then the body"));
        assert!(!mid("we read the quick", "# then the body"));
        assert!(!mid("we read the quick", "3. then the body"));
        assert!(mid("we read the quick", "3 then the body"));
        assert!(!mid("we read the quick", "(header:) then the body"));
        assert!(!mid("we read the quick", "<div> then the body"));
        assert!(mid("we read the quick", "<span> then the body"));
    }

    #[test]
    fn a_bare_relative_pronoun_gives_way_to_a_comma_earlier_on_the_line() {
        assert!(mid(
            "with the cache from the previous build, so only the layers",
            "that changed are rebuilt"
        ));
        assert!(!mid("the one file, not the backup,", "which holds the settings"));
        assert!(mid("the one file, not the backup", "which holds the settings"));
        assert!(mid("It is read once. The output uses the same name", "as the input"));
    }

    #[test]
    fn a_bare_relative_pronoun_without_an_earlier_comma_starts_a_clause() {
        assert!(!mid("so only the layers", "that changed are rebuilt"));
        assert!(!mid("the docs say", "that the value is ignored on Windows"));
        assert!(!mid("which marks an archive entry", "as a favourite of the reader"));
        assert!(!mid("the values (a, b) of the layers", "that changed"));
    }

    #[test]
    fn a_subordinating_connector_starting_with_as_starts_a_clause() {
        for line_b in [
            "as long as the lock file is unchanged",
            "as soon as one of the tests fails",
            "as if nothing had happened",
            "as though it were new",
        ] {
            assert!(
                !mid("the cache is reused, even by every later build", line_b),
                "{line_b}"
            );
        }
    }

    #[test]
    fn a_configured_clause_starter_still_starts_a_clause() {
        let options = FormatOptions {
            clause_starters: vec!["whereupon".to_string()],
            ..FormatOptions::default()
        };
        assert!(!is_mid_clause_break(
            &tokens("the build finished"),
            &tokens("whereupon the tests ran"),
            HardBreak::None,
            &options
        ));
    }

    #[test]
    fn skips_short_lines_keys_structure_and_capitalized_starts() {
        assert!(!mid("Parameters", "foo bar baz"));
        assert!(!mid("two words", "foo bar baz"));
        assert!(!mid("reads the header", "size: bytes"));
        assert!(!mid("reads the header", "- item"));
        assert!(!mid("Returns the parsed config", "Use this for tests"));
        assert!(!mid("the quick brown", ""));
    }

    #[test]
    fn hard_break_is_never_mid_clause() {
        assert!(!is_mid_clause_break(
            &tokens("roses are red"),
            &tokens("violets are blue"),
            HardBreak::Spaces,
            &FormatOptions::default()
        ));
    }
}

#[cfg(test)]
mod test_fixture_coverage {
    use super::*;
    use crate::test_helpers::*;

    #[test]
    fn every_clause_word_starts_a_line_of_a_fixture() {
        assert_fixture_lines_start_with(CLAUSE_TIER_1, "CLAUSE_TIER_1");
        assert_fixture_lines_start_with(CLAUSE_TIER_2, "CLAUSE_TIER_2");
        assert_fixture_lines_start_with(CLAUSE_TIER_3, "CLAUSE_TIER_3");
        assert_fixture_lines_start_with(CLAUSE_TIER_4, "CLAUSE_TIER_4");
        let pairs: Vec<String> = CLAUSE_PAIRS
            .iter()
            .map(|(first, rest)| format!("{first} {rest}"))
            .collect();
        let pairs: Vec<&str> = pairs.iter().map(String::as_str).collect();
        assert_fixture_lines_start_with(&pairs, "CLAUSE_PAIRS");
    }

    #[test]
    fn every_dangling_word_ends_a_line_of_a_fixture() {
        assert_fixture_lines_end_with(DANGLING_WORDS, "DANGLING_WORDS");
    }

    #[test]
    fn every_phrase_conjunction_appears_in_a_fixture() {
        assert_fixtures_contain(PHRASE_CONJUNCTIONS, "PHRASE_CONJUNCTIONS");
    }

    #[test]
    fn every_quote_and_emphasis_marker_appears_in_a_fixture() {
        let quotes = ['"', '\'', '“', '‘', '«', '”', '’', '»'];
        let emphasis = ['*', '_', '~'];
        assert!(emphasis.iter().all(|marker| is_emphasis_marker(*marker)));
        assert_fixtures_contain_characters(&quotes, "quote");
        assert_fixtures_contain_characters(&emphasis, "emphasis marker");
    }

    #[test]
    fn both_ellipsis_forms_appear_in_a_fixture() {
        assert_fixtures_contain(&["...", "…"], "ellipsis");
    }
}

#[cfg(test)]
mod test_boundaries_mutation_gaps {
    use super::super::tokenizer::tokenize_line;
    use super::*;

    #[test]
    fn emphasis_events_cover_tildes_matching_markers_delimited_and_mixed_markers() {
        // Single tilde does not open/close emphasis, whereas double tilde does.
        let tokens = tokenize_line(
            "~/.config and ~~strike through~~ and *single* and *_mixed_* and `*code*`",
            0,
            false,
        );
        let mut events = Vec::new();
        for (position, token) in tokens.iter().enumerate() {
            collect_emphasis_events(token, position, &mut events);
        }
        assert_eq!(events.len(), 2);
        assert!(events[0].opens);
        assert!(!events[1].opens);

        // Different opening and closing markers on one token emit both events.
        let mixed = tokenize_line("*word_", 0, false);
        let mut mixed_events = Vec::new();
        collect_emphasis_events(&mixed[0], 0, &mut mixed_events);
        assert_eq!(mixed_events.len(), 2);

        // Single trailing tilde does not emit a close event.
        let trailing_tilde = tokenize_line("approx~", 0, false);
        let mut tilde_events = Vec::new();
        collect_emphasis_events(&trailing_tilde[0], 0, &mut tilde_events);
        assert_eq!(tilde_events.len(), 0);

        // Delimited code span holding `*` does not emit emphasis events.
        let code_token = tokenize_line("`*bold`", 0, false);
        assert!(is_delimited(code_token[0].kind));
        assert!(holds_emphasis_marker(&code_token[0]));
        let mut code_events = Vec::new();
        collect_emphasis_events(&code_token[0], 0, &mut code_events);
        assert_eq!(code_events.len(), 0);
    }

    #[test]
    fn oversized_parenthesis_and_mismatched_brackets_respect_budgets_and_kind() {
        let tokens = tokenize_line("(alpha beta) [gamma delta]", 0, false);
        let mut pairs = Vec::new();
        let mut stack = Vec::new();
        for (position, token) in tokens.iter().enumerate() {
            collect_bracket_pairs_for_token(token, position, &mut stack, &mut pairs);
        }
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].kind, BracketKind::Parenthesis);
        assert_eq!(pairs[1].kind, BracketKind::Other);

        // Mismatched `[...)` produces `BracketKind::Other`, not `Parenthesis`.
        let mismatched = tokenize_line("[alpha beta)", 0, false);
        let mut mismatch_pairs = Vec::new();
        let mut mismatch_stack = Vec::new();
        for (position, token) in mismatched.iter().enumerate() {
            collect_bracket_pairs_for_token(token, position, &mut mismatch_stack, &mut mismatch_pairs);
        }
        assert_eq!(mismatch_pairs[0].kind, BracketKind::Other);

        // Check exact `first_budget` vs `rest_budget` and exact width boundary (`>` vs `>=`).
        let widths = [0, 6, 13, 20];
        let at_start = BracketPair {
            open: 0,
            close: 1,
            kind: BracketKind::Parenthesis,
        };
        assert!(!is_oversized_parenthesis(at_start, &widths, 13, 5));
        assert!(is_oversized_parenthesis(at_start, &widths, 12, 50));

        let mid_line = BracketPair {
            open: 1,
            close: 2,
            kind: BracketKind::Parenthesis,
        };
        // Width of tokens 1..=2 is (20 - 6) - 1 = 13.
        assert!(!is_oversized_parenthesis(mid_line, &widths, 5, 13));
        assert!(is_oversized_parenthesis(mid_line, &widths, 50, 12));
    }

    #[test]
    fn touches_dash_and_clause_word_rank_handle_trailing_em_dash_and_length_bounds() {
        let tokens = tokenize_line("word— next", 0, false);
        assert!(touches_dash(&tokens[0], &tokens[1]));

        assert_eq!(clause_word_rank(""), None);
        assert_eq!(clause_word_rank(&"a".repeat(MAX_CLAUSE_WORD + 1)), None);
        assert!(clause_word_rank("because").is_some());
        assert_eq!(clause_word_rank("notaclause"), None);
    }

    #[test]
    fn emphasis_run_skips_openers_and_closers_only() {
        assert_eq!(emphasis_run("(*word".chars()), (1, '*'));
        assert_eq!(emphasis_run("word*".chars()), (0, '\0'));
    }
}
