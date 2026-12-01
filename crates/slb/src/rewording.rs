//! Semicolon and dash rewording for the semantic line breaks formatter.
//!
//! Splits the tokens of a paragraph into segments at sentence boundaries,
//! turns a semicolon or a dash that separates two clauses into a period and a new sentence,
//! and reports the places it refuses to reword.

use std::ops::Range;

use super::boundaries::{
    BracketKind, BracketPair, bracket_depths_from_pairs, clause_rank, collect_emphasis_events, collect_quote_events,
    ends_sentence, is_mid_clause_break, is_sentence_end, lines_ending_inside, lines_ending_inside_fitting_brackets,
    matched_bracket_pairs_from_refs, token_depths_from_refs,
};
use super::line_breaks::comfortable_fill;
use super::options::FormatOptions;
use super::paragraph::{HardBreak, Paragraph};
use super::reflow::{capitalize, prefix_width};
use super::token::{Token, TokenKind, is_closer};
use super::tokenizer::{RE_LOWERCASE_WORD, contains_word};
use super::violation::{Violation, ViolationKind};

/// Auxiliary and copular verb forms whose presence marks a span as its own finite clause,
/// rather than a short phrase, such as a noun phrase or an adverb, that reads fine beside a comma.
const FINITE_VERB_MARKERS: &[&str] = &[
    "is", "was", "were", "are", "am", "has", "have", "had", "will", "would", "could", "should", "can", "may", "might",
    "must", "does", "do", "did",
];

/// Minimum number of tokens inside parentheses before a semicolon there is rewritten to a comma.
///
/// A two token pair such as `(a; b)` reads as notation rather than prose and is left alone.
const MIN_PARENTHETICAL_TOKENS: usize = 3;

/// A run of tokens that is reflowed as one unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment<'text> {
    /// Tokens of the segment in order.
    pub tokens: Vec<Token<'text>>,
    /// Hard break marker at the end of the segment.
    pub hard_break: HardBreak,
    /// Whether joining or rewording changed the segment, forcing a re-split.
    pub modified: bool,
    /// Index of the single paragraph line the segment came from, when it covers exactly one line.
    pub source_line: Option<usize>,
}

/// Punctuation, sentence-starting capitalization, and whether a new sentence starts, for a dash rewrite.
struct DashRewrite {
    /// Punctuation that replaces the dash, or `None` when the dash is dropped without a replacement.
    punctuation: Option<char>,
    /// Capitalized core of the token after the dash, when the rewrite starts a new sentence with it.
    capitalized_core: Option<String>,
    /// Whether the rewrite starts a new sentence after the dash.
    starts_new_sentence: bool,
    /// Reason the dash is left for a person to reword, when it cannot be rewritten automatically.
    unfixable: Option<&'static str>,
}

/// Planned action for one semicolon token in a paragraph.
struct SemicolonDecision {
    /// Index of the segment holding the semicolon token.
    segment_index: usize,
    /// Index of the semicolon token within its segment.
    token_index: usize,
    /// One based line number reported in the violation.
    line: usize,
    /// Whether the token following the semicolon lives in the same segment.
    within_segment: bool,
    /// Rewrite or refusal to apply.
    action: SemicolonAction,
}

/// How a semicolon is rewritten, or why it is left for a person to reword.
enum SemicolonAction {
    Sentence {
        capitalized_core: Option<String>,
        force_break: bool,
    },
    Comma,
    Refuse(&'static str),
}

/// Group paragraph lines into segments, joining lines that end mid-clause.
pub(super) fn build_segments<'text>(
    paragraph: &Paragraph,
    line_tokens: Vec<Vec<Token<'text>>>,
    options: &FormatOptions,
) -> (Vec<Segment<'text>>, Vec<Violation>) {
    let mut segments = Vec::new();
    let mut violations = Vec::new();
    let mut current: Option<Segment> = None;
    let pack_sentences = options.packs_sentences() || list_item_fits_on_one_line(paragraph, options);
    let first_budget = options
        .max_width
        .saturating_sub(prefix_width(&paragraph.first_prefix, options.tab_width));
    let rest_budget = options
        .max_width
        .saturating_sub(prefix_width(&paragraph.rest_prefix, options.tab_width));
    let inside_brackets = lines_ending_inside_fitting_brackets(&line_tokens, first_budget, rest_budget);
    let inside_emphasis = lines_ending_inside(&line_tokens, collect_emphasis_events);
    let inside_quotes = lines_ending_inside(&line_tokens, collect_quote_events);
    for (index, tokens) in line_tokens.into_iter().enumerate() {
        let hard_break = paragraph.hard_breaks.get(index).copied().unwrap_or_default();
        let Some(mut segment) = current.take() else {
            current = Some(Segment {
                tokens,
                hard_break,
                modified: false,
                source_line: Some(index),
            });
            continue;
        };
        let previous_break = paragraph.hard_breaks.get(index - 1).copied().unwrap_or_default();
        let unclosed_bracket = inside_brackets.get(index - 1).copied().unwrap_or_default();
        let unclosed_emphasis = inside_emphasis.get(index - 1).copied().unwrap_or_default();
        let unclosed_quote = inside_quotes.get(index - 1).copied().unwrap_or_default();
        let inside_group =
            previous_break == HardBreak::None && (unclosed_bracket || unclosed_emphasis || unclosed_quote);
        // A token wider than any line has to start a line of its own,
        // so the break in front of it is the only one there is and joining across it changes nothing.
        let before_unbreakable = tokens.first().is_some_and(|first| first.width() > rest_budget);
        let mid_clause = options.rules.mid_clause_break
            && !before_unbreakable
            && (inside_group || is_mid_clause_break(&segment.tokens, &tokens, previous_break, options));
        if mid_clause {
            let message = if unclosed_bracket && inside_group {
                "line breaks inside brackets"
            } else if unclosed_quote && inside_group {
                "line breaks inside quotes"
            } else if inside_group {
                "line breaks inside an emphasized phrase"
            } else {
                "line breaks in the middle of a clause"
            };
            violations.push(Violation {
                line: paragraph.start_line + index,
                column: None,
                kind: ViolationKind::MidClauseBreak,
                message: message.into(),
                fixable: true,
            });
        }
        let join = mid_clause || (pack_sentences && previous_break == HardBreak::None);
        if join {
            segment.tokens.extend(tokens);
            segment.hard_break = hard_break;
            segment.modified = true;
            segment.source_line = None;
            current = Some(segment);
        } else {
            segments.push(segment);
            current = Some(Segment {
                tokens,
                hard_break,
                modified: false,
                source_line: Some(index),
            });
        }
    }
    if let Some(segment) = current {
        segments.push(segment);
    }
    (segments, violations)
}

/// Apply the semicolon and em dash rewrites to all segments.
///
/// Semicolons run before dashes so sentence boundaries introduced by semicolon rewrites are visible
/// when `reword_dashes` decides whether two dashes belong to the same sentence.
pub(super) fn reword_segments(
    segments: &mut [Segment],
    options: &FormatOptions,
    line_offset: usize,
    violations: &mut Vec<Violation>,
) {
    if options.rules.semicolon {
        reword_semicolons(segments, options, line_offset, violations);
    }
    if options.rules.em_dash
        && segments
            .iter()
            .any(|segment| segment.tokens.iter().any(|token| token.kind == TokenKind::Dash))
    {
        let depths = paragraph_bracket_and_quote_depths(segments);
        let mut offset = 0;
        for segment in segments.iter_mut() {
            let count = segment.tokens.len();
            let slice = depths.get(offset..=offset + count).unwrap_or_default();
            reword_dashes(segment, slice, options, line_offset, violations);
            offset += count;
        }
    }
}

/// Join the segments around a change when the line break between them falls inside a sentence.
///
/// Reflowing a sentence means the old break in the middle of it is no longer meaningful,
/// so the whole sentence is re-broken at its best boundary instead.
/// Breaks at sentence ends and hard breaks are always kept,
/// so sentences that already have their own line stay on it.
pub(super) fn merge_changed_sentences(segments: &mut Vec<Segment>, options: &FormatOptions) {
    let mut merged: Vec<Segment> = Vec::with_capacity(segments.len());
    for next in segments.drain(..) {
        let should_merge = merged.last().is_some_and(|previous: &Segment| {
            previous.hard_break == HardBreak::None
                && !next.tokens.is_empty()
                && previous.tokens.last().is_some_and(|last| !ends_sentence(last, options))
                && (previous.modified || next.modified)
                && !dash_at_line_edge(previous, &next)
        });
        if should_merge {
            let previous = merged
                .last_mut()
                .expect("just checked should_merge against merged.last()");
            previous.tokens.extend(next.tokens);
            previous.hard_break = next.hard_break;
            previous.modified = true;
            previous.source_line = None;
        } else {
            merged.push(next);
        }
    }
    *segments = merged;
}

/// Whether a list item is short enough for all of its prose to sit on the one line the marker starts.
///
/// A list reads best when one item is one line,
/// so the sentences of an item that fits there are joined rather than left on lines of their own.
/// The width they have to fit is the comfortable one the formatter lays its own lines out to,
/// not the limit, so an item is only joined when the line it becomes has room left in it.
/// A hard break in the middle of an item is the author asking for the lines, so such an item is left alone.
fn list_item_fits_on_one_line(paragraph: &Paragraph, options: &FormatOptions) -> bool {
    if !paragraph.list_item || !options.rules.mid_clause_break || paragraph.lines.len() < 2 {
        return false;
    }
    if paragraph
        .hard_breaks
        .iter()
        .take(paragraph.lines.len() - 1)
        .any(|hard_break| *hard_break != HardBreak::None)
    {
        return false;
    }
    let budget = options
        .max_width
        .saturating_sub(prefix_width(&paragraph.first_prefix, options.tab_width));
    // One space joins each pair of lines, which is what the reflow does with them too.
    let joined = paragraph.lines.iter().map(|line| line.chars().count()).sum::<usize>() + paragraph.lines.len() - 1;
    joined <= comfortable_fill(budget)
}

/// Whether a dash ends the first segment or starts the second.
///
/// A dash at the edge of a line is left for a person to reword,
/// and merging would move it into the middle of a line where the next run rewrites it,
/// so the line break next to it is kept.
fn dash_at_line_edge(previous: &Segment<'_>, next: &Segment<'_>) -> bool {
    let is_dash = |token: &Token<'_>| token.kind == TokenKind::Dash;
    previous.tokens.last().is_some_and(is_dash) || next.tokens.first().is_some_and(is_dash)
}

/// Replace standalone dashes with the punctuation that reads best in their place.
///
/// A single dash usually extends the sentence it sits in,
/// so it becomes a period and the text after it becomes a new sentence.
/// When that text cannot start a sentence the dash becomes a colon instead,
/// which introduces the rest without changing a word.
/// A pair of dashes in one sentence encloses an aside, so both become commas.
fn reword_dashes(
    segment: &mut Segment,
    depths: &[usize],
    options: &FormatOptions,
    line_offset: usize,
    violations: &mut Vec<Violation>,
) {
    let dashes: Vec<usize> = segment
        .tokens
        .iter()
        .enumerate()
        .filter(|(_, token)| token.kind == TokenKind::Dash)
        .map(|(index, _)| index)
        .collect();
    if dashes.is_empty() {
        return;
    }
    let count = segment.tokens.len();
    let mut removed = vec![false; count];
    for index in dashes {
        let line = line_offset + segment.tokens.get(index).map_or(0, |token| token.origin_line);
        // Rewriting one of two dashes in a row leaves the other beside new punctuation,
        // which the next run would rewrite again, so a run of dashes is left as written.
        let beside_dash = [index.checked_sub(1), Some(index + 1)]
            .into_iter()
            .flatten()
            .any(|neighbour| {
                segment
                    .tokens
                    .get(neighbour)
                    .is_some_and(|token| token.kind == TokenKind::Dash)
            });
        if beside_dash {
            violations.push(Violation {
                line,
                column: None,
                kind: ViolationKind::EmDash,
                message: "repeated dashes cannot be rewritten automatically".into(),
                fixable: false,
            });
            continue;
        }
        if index == 0 || index + 1 == count {
            violations.push(Violation {
                line,
                column: None,
                kind: ViolationKind::EmDash,
                message: "dash at the edge of a sentence cannot be rewritten automatically".into(),
                fixable: false,
            });
            continue;
        }
        let rewrite = dash_rewrite(&segment.tokens, index, depths, options);
        if let Some(reason) = rewrite.unfixable {
            violations.push(Violation {
                line,
                column: None,
                kind: ViolationKind::EmDash,
                message: reason.into(),
                fixable: false,
            });
            continue;
        }
        if let Some(previous) = segment.tokens.get_mut(index - 1) {
            if let Some(punctuation) = rewrite.punctuation {
                previous.push_trailing(punctuation);
            }
            previous.force_break_after |= rewrite.starts_new_sentence && !options.packs_sentences();
        }
        if let Some(core) = rewrite.capitalized_core
            && let Some(next) = segment.tokens.get_mut(index + 1)
        {
            next.set_core(core);
        }
        if let Some(slot) = removed.get_mut(index) {
            *slot = true;
        }
        violations.push(Violation {
            line,
            column: None,
            kind: ViolationKind::EmDash,
            message: dash_message(rewrite.punctuation).into(),
            fixable: true,
        });
        segment.modified = true;
    }
    let mut index = 0;
    segment.tokens.retain(|_| {
        let keep = !removed.get(index).copied().unwrap_or_default();
        index += 1;
        keep
    });
}

/// Nesting depth of brackets and quotes before each token across every segment of the paragraph.
fn paragraph_bracket_and_quote_depths(segments: &[Segment<'_>]) -> Vec<usize> {
    let all_tokens: Vec<&Token<'_>> = segments.iter().flat_map(|segment| segment.tokens.iter()).collect();
    let pairs = matched_bracket_pairs_from_refs(&all_tokens);
    let brackets = bracket_depths_from_pairs(&pairs, all_tokens.len());
    let quotes = token_depths_from_refs(&all_tokens, collect_quote_events);
    (0..=all_tokens.len())
        .map(|index| brackets.get(index).copied().unwrap_or_default() + quotes.get(index).copied().unwrap_or_default())
        .collect()
}

/// Work out the punctuation that replaces the dash at `index` and whether it starts a new sentence.
///
/// No punctuation means the text before the dash already ends a clause,
/// so the dash is dropped and nothing takes its place.
/// A comma is used where a new sentence would read wrong:
/// inside brackets or quotes, between a pair of dashes that encloses a short phrase,
/// before a single trailing word, and before a clause word that carries the sentence on.
/// A pair of dashes whose enclosed span carries its own auxiliary or copular verb reads as a full clause,
/// not a short aside, so it is left for a person to reword instead of becoming a comma splice.
/// A colon is used where the text before the dash names what follows it,
/// and where code like text on either side rules out capitalizing a name into a new sentence.
fn dash_rewrite(tokens: &[Token<'_>], index: usize, depths: &[usize], options: &FormatOptions) -> DashRewrite {
    let previous = tokens.get(index - 1);
    let next = tokens.get(index + 1);
    if previous.is_some_and(|previous| previous.ends_clause_punctuation() || previous.ends_sentence_punctuation()) {
        return DashRewrite {
            punctuation: None,
            capitalized_core: None,
            starts_new_sentence: false,
            unfixable: None,
        };
    }
    let inside_brackets = depths.get(index).copied().unwrap_or_default() > 0;
    let sentence = sentence_bounds(tokens, index, options);
    let sentence_start = sentence.start;
    let sentence_end = sentence.end;
    let partner_dash = tokens
        .get(sentence)
        .unwrap_or_default()
        .iter()
        .enumerate()
        .find(|(offset, token)| sentence_start + offset != index && token.kind == TokenKind::Dash)
        .map(|(offset, _)| sentence_start + offset);
    if inside_brackets {
        return DashRewrite {
            punctuation: Some(','),
            capitalized_core: None,
            starts_new_sentence: false,
            unfixable: None,
        };
    }
    // Both dashes of a pair are decided from the span between them,
    // so a clause word after the opening dash cannot turn it into a comma while its partner stays.
    if let Some(partner) = partner_dash {
        let (span_start, span_end) = if partner > index {
            (index + 1, partner)
        } else {
            (partner + 1, index)
        };
        let reads_as_a_clause = tokens
            .get(span_start..span_end)
            .unwrap_or_default()
            .iter()
            .any(|token| contains_word(FINITE_VERB_MARKERS, &token.core));
        if reads_as_a_clause {
            return DashRewrite {
                punctuation: None,
                capitalized_core: None,
                starts_new_sentence: false,
                unfixable: Some(
                    "the pair of dashes encloses what reads as its own clause, so it is left for a person to reword",
                ),
            };
        }
        return DashRewrite {
            punctuation: Some(','),
            capitalized_core: None,
            starts_new_sentence: false,
            unfixable: None,
        };
    }
    // A single word after the dash trails the sentence as an afterthought,
    // and a sentence of its own would read as a fragment.
    let trails_sentence = index + 2 >= sentence_end;
    // A clause word after the dash joins what follows to the clause before it,
    // so "a semicolon, and a dash" continues the sentence instead of starting a new one.
    let joins_clause = clause_rank(tokens, index + 1, options).is_some();
    if trails_sentence || joins_clause {
        return DashRewrite {
            punctuation: Some(','),
            capitalized_core: None,
            starts_new_sentence: false,
            unfixable: None,
        };
    }
    // A name before the dash is what the text after it describes,
    // as in `"a_file.mp4" — index 29`, which a colon introduces without touching a word.
    let labels_what_follows =
        previous.is_some_and(|previous| previous.is_atom() || is_quoted(previous) || looks_like_code(previous));
    if labels_what_follows || next.is_some_and(looks_like_code) {
        return DashRewrite {
            punctuation: Some(':'),
            capitalized_core: None,
            starts_new_sentence: false,
            unfixable: None,
        };
    }
    if let Some(core) = next.and_then(|next| capitalize_token(next, options)) {
        return DashRewrite {
            punctuation: Some('.'),
            capitalized_core: Some(core),
            starts_new_sentence: true,
            unfixable: None,
        };
    }
    if next.is_some_and(can_start_sentence_unchanged) {
        return DashRewrite {
            punctuation: Some('.'),
            capitalized_core: None,
            starts_new_sentence: true,
            unfixable: None,
        };
    }
    DashRewrite {
        punctuation: Some(':'),
        capitalized_core: None,
        starts_new_sentence: false,
        unfixable: None,
    }
}

/// Token range of the sentence that holds the token at `index`.
fn sentence_bounds(tokens: &[Token<'_>], index: usize, options: &FormatOptions) -> Range<usize> {
    let start = (0..index)
        .rev()
        .find(|position| is_sentence_end(tokens, *position, options))
        .map_or(0, |position| position + 1);
    let end = (index..tokens.len())
        .find(|position| is_sentence_end(tokens, *position, options))
        .map_or(tokens.len(), |position| position + 1);
    start..end
}

/// Split clauses joined with a semicolon into separate sentences,
/// or replace a semicolon inside a short parenthetical with a comma.
fn reword_semicolons(
    segments: &mut [Segment],
    options: &FormatOptions,
    line_offset: usize,
    violations: &mut Vec<Violation>,
) {
    let has_semicolon = segments
        .iter()
        .any(|segment| segment.tokens.iter().any(|token| token.trailing.ends_with(';')));
    if !has_semicolon {
        return;
    }
    let decisions = plan_semicolon_decisions(segments, options, line_offset);
    for decision in decisions {
        match decision.action {
            SemicolonAction::Refuse(reason) => {
                violations.push(Violation {
                    line: decision.line,
                    column: None,
                    kind: ViolationKind::Semicolon,
                    message: format!("semicolon joins clauses, {reason}").into(),
                    fixable: false,
                });
            }
            SemicolonAction::Comma => {
                if let Some(segment) = segments.get_mut(decision.segment_index)
                    && let Some(token) = segment.tokens.get_mut(decision.token_index)
                {
                    token.replace_trailing_end(',');
                    segment.modified = true;
                }
                violations.push(Violation {
                    line: decision.line,
                    column: None,
                    kind: ViolationKind::Semicolon,
                    message: "semicolon replaced with a comma".into(),
                    fixable: true,
                });
            }
            SemicolonAction::Sentence {
                capitalized_core,
                force_break,
            } => {
                if let Some(segment) = segments.get_mut(decision.segment_index)
                    && let Some(token) = segment.tokens.get_mut(decision.token_index)
                {
                    token.replace_trailing_end('.');
                    token.force_break_after = force_break;
                    segment.modified = true;
                }
                let (next_segment, next_index) = if decision.within_segment {
                    (decision.segment_index, decision.token_index + 1)
                } else {
                    (decision.segment_index + 1, 0)
                };
                if let Some(new_core) = capitalized_core
                    && let Some(next_segment) = segments.get_mut(next_segment)
                    && let Some(next_token) = next_segment.tokens.get_mut(next_index)
                {
                    next_token.set_core(new_core);
                    next_segment.modified = true;
                }
                violations.push(Violation {
                    line: decision.line,
                    column: None,
                    kind: ViolationKind::Semicolon,
                    message: "semicolon replaced with a period and a new sentence".into(),
                    fixable: true,
                });
            }
        }
    }
}

/// Plan the rewrite or refusal for every semicolon across the segments of one paragraph.
fn plan_semicolon_decisions(
    segments: &[Segment<'_>],
    options: &FormatOptions,
    line_offset: usize,
) -> Vec<SemicolonDecision> {
    let all_tokens: Vec<&Token<'_>> = segments.iter().flat_map(|segment| segment.tokens.iter()).collect();
    let bracket_pairs = matched_bracket_pairs_from_refs(&all_tokens);
    let bracket_depths = bracket_depths_from_pairs(&bracket_pairs, all_tokens.len());
    let quote_depths = token_depths_from_refs(&all_tokens, collect_quote_events);
    let mut decisions = Vec::new();
    let mut flat_offset = 0;
    for (segment_index, segment) in segments.iter().enumerate() {
        for (token_index, token) in segment.tokens.iter().enumerate() {
            let flat_index = flat_offset + token_index;
            if !token.trailing.ends_with(';') {
                continue;
            }
            let within_segment = token_index + 1 < segment.tokens.len();
            let crosses_segment = !within_segment && segment.hard_break == HardBreak::None;
            let next = if within_segment {
                segment.tokens.get(token_index + 1)
            } else if crosses_segment {
                segments.get(segment_index + 1).and_then(|next| next.tokens.first())
            } else {
                None
            };
            let action = semicolon_action(
                &all_tokens,
                flat_index,
                next,
                within_segment,
                &bracket_pairs,
                &bracket_depths,
                &quote_depths,
                options,
            );
            decisions.push(SemicolonDecision {
                segment_index,
                token_index,
                line: line_offset + token.origin_line,
                within_segment,
                action,
            });
        }
        flat_offset += segment.tokens.len();
    }
    decisions
}

/// Decide how to rewrite the semicolon at `flat_index`, or why it must be left alone.
#[expect(
    clippy::too_many_arguments,
    reason = "passing precomputed paragraph token tables avoids rebuilding them per semicolon"
)]
fn semicolon_action(
    tokens: &[&Token<'_>],
    flat_index: usize,
    next: Option<&Token<'_>>,
    within_segment: bool,
    bracket_pairs: &[BracketPair],
    bracket_depths: &[usize],
    quote_depths: &[usize],
    options: &FormatOptions,
) -> SemicolonAction {
    let Some(token) = tokens.get(flat_index).copied() else {
        return SemicolonAction::Refuse("nothing follows it");
    };
    let Some(next) = next else {
        return SemicolonAction::Refuse("nothing follows it");
    };
    if quote_depths.get(flat_index + 1).copied().unwrap_or_default() > 0 {
        return SemicolonAction::Refuse("it is inside brackets or quotes");
    }
    let bracket_depth = bracket_depths.get(flat_index + 1).copied().unwrap_or_default();
    if looks_like_code(token) || looks_like_code(next) {
        return SemicolonAction::Refuse("the text looks like code");
    }
    if bracket_depth > 0 {
        return parenthetical_semicolon_action(tokens, flat_index, next, bracket_depth, bracket_pairs, options);
    }
    let capitalized_core = capitalize_token(next, options);
    if capitalized_core.is_none() && !can_start_sentence_unchanged(next) {
        return SemicolonAction::Refuse("the next word cannot be capitalized");
    }
    SemicolonAction::Sentence {
        capitalized_core,
        force_break: within_segment && !options.packs_sentences(),
    }
}

/// Decide how to rewrite a semicolon inside brackets, allowing safe rewrites inside simple parentheses.
///
/// A standalone parenthetical sentence such as `(First clause; second clause.)` splits into two sentences
/// without forcing a line break.
/// A short non-clause parenthetical without internal commas or finite auxiliary verbs,
/// such as `(default mode; never pushes images)`, becomes comma separated.
/// Anything else stays unfixable so code, super-commas, and comma splices are never mangled.
fn parenthetical_semicolon_action(
    tokens: &[&Token<'_>],
    flat_index: usize,
    next: &Token<'_>,
    bracket_depth: usize,
    bracket_pairs: &[BracketPair],
    options: &FormatOptions,
) -> SemicolonAction {
    if bracket_depth != 1 {
        return SemicolonAction::Refuse("it is inside brackets or quotes");
    }
    let Some(pair) = bracket_pairs
        .iter()
        .find(|pair| pair.kind == BracketKind::Parenthesis && pair.open <= flat_index && flat_index < pair.close)
    else {
        return SemicolonAction::Refuse("it is inside brackets or quotes");
    };
    let (Some(open_token), Some(close_token)) = (tokens.get(pair.open).copied(), tokens.get(pair.close).copied())
    else {
        return SemicolonAction::Refuse("it is inside brackets or quotes");
    };
    if !open_token.leading.contains('(') {
        return SemicolonAction::Refuse("it is inside brackets or quotes");
    }
    let has_other_semicolon = (pair.open..=pair.close)
        .filter(|&index| index != flat_index)
        .any(|index| tokens.get(index).is_some_and(|item| item.trailing.ends_with(';')));
    if has_other_semicolon {
        return SemicolonAction::Refuse("it is inside brackets or quotes");
    }
    if starts_sentence_inside_paren(open_token) && ends_sentence_inside_paren(close_token) {
        let capitalized_core = capitalize_token(next, options);
        if capitalized_core.is_some() || can_start_sentence_unchanged(next) {
            return SemicolonAction::Sentence {
                capitalized_core,
                force_break: false,
            };
        }
    }
    if pair.close - pair.open + 1 < MIN_PARENTHETICAL_TOKENS {
        return SemicolonAction::Refuse("it is inside brackets or quotes");
    }
    if parenthetical_has_comma(tokens, pair) || parenthetical_has_finite_verb(tokens, pair) {
        return SemicolonAction::Refuse("it is inside brackets or quotes");
    }
    SemicolonAction::Comma
}

/// Whether the opening token of a parenthetical starts a capitalized sentence directly after `(`.
fn starts_sentence_inside_paren(token: &Token<'_>) -> bool {
    token.leading.ends_with('(') && token.core.chars().next().is_some_and(char::is_uppercase)
}

/// Whether the closing token of a parenthetical ends with sentence punctuation before `)`.
fn ends_sentence_inside_paren(token: &Token<'_>) -> bool {
    token
        .trailing
        .find(')')
        .and_then(|close| token.trailing.get(..close))
        .is_some_and(|before| before.trim_end_matches(is_closer).ends_with(['.', '!', '?']))
}

/// Whether any token inside the parenthetical carries a prose comma before the closing `)`.
fn parenthetical_has_comma(tokens: &[&Token<'_>], pair: &BracketPair) -> bool {
    for index in pair.open..=pair.close {
        let Some(token) = tokens.get(index).copied() else {
            continue;
        };
        let relevant = if index == pair.close {
            token
                .trailing
                .find(')')
                .and_then(|close| token.trailing.get(..close))
                .unwrap_or_default()
        } else {
            token.trailing.as_ref()
        };
        if relevant.contains(',') {
            return true;
        }
    }
    false
}

/// Whether any plain word inside the parenthetical is a finite auxiliary or copular verb.
fn parenthetical_has_finite_verb(tokens: &[&Token<'_>], pair: &BracketPair) -> bool {
    (pair.open..=pair.close).any(|index| {
        tokens
            .get(index)
            .is_some_and(|token| token.kind == TokenKind::Word && contains_word(FINITE_VERB_MARKERS, &token.core))
    })
}

/// Whether the token is wrapped in quotes, which makes it a name rather than a word of the sentence.
fn is_quoted(token: &Token<'_>) -> bool {
    token.leading.contains(['"', '\'', '\u{201c}', '\u{2018}', '«'])
        && token.trailing.contains(['"', '\'', '\u{201d}', '\u{2019}', '»'])
}

/// Whether a token is code-like enough that rewording it would be wrong.
fn looks_like_code(token: &Token<'_>) -> bool {
    match token.kind {
        TokenKind::Identifier => true,
        TokenKind::Word => {
            let core = &token.core;
            core.contains(['(', ')', '=', '{', '}']) || core.contains("::") || core.contains("->")
        }
        _ => false,
    }
}

/// Whether the token can start a sentence without changing its text.
fn can_start_sentence_unchanged(token: &Token<'_>) -> bool {
    if matches!(
        token.kind,
        TokenKind::Code | TokenKind::Url | TokenKind::Link | TokenKind::Html | TokenKind::Number | TokenKind::Version
    ) {
        return true;
    }
    token
        .core
        .chars()
        .next()
        .is_some_and(|first| first.is_uppercase() || first.is_ascii_digit())
}

/// Capitalized core for a token that starts a new sentence, or `None` when no change is needed or possible.
fn capitalize_token(token: &Token<'_>, options: &FormatOptions) -> Option<String> {
    if token.kind != TokenKind::Word || !RE_LOWERCASE_WORD.is_match(&token.core) {
        return None;
    }
    if options
        .preserve_lowercase
        .iter()
        .any(|word| word.eq_ignore_ascii_case(&token.core))
    {
        return None;
    }
    Some(capitalize(&token.core))
}

/// Message for the dash violation the punctuation resolves it with.
const fn dash_message(punctuation: Option<char>) -> &'static str {
    match punctuation {
        Some('.') => "dash replaced with a period and a new sentence",
        Some(':') => "dash replaced with a colon",
        Some(_) => "dash replaced with a comma",
        None => "dash removed where the text already ends a clause",
    }
}

#[cfg(test)]
mod test_rewording {
    use super::super::reflow::reflow_paragraph;
    use super::*;
    use crate::options::RuleSet;
    use crate::test_helpers::*;

    #[test]
    fn semicolon_becomes_period_and_capitalized_sentence() {
        let outcome = reflow(&["run it; then check the result"], 120);
        assert_eq!(
            outcome.lines,
            Some(vec!["run it.".to_string(), "Then check the result".to_string()])
        );
        assert_eq!(summary(&outcome), vec![(ViolationKind::Semicolon, true)]);
    }

    #[test]
    fn semicolon_capitalizes_a_hyphenated_lowercase_word() {
        let outcome = reflow(
            &["the shared helper runs; per-operation wrappers select arguments"],
            120,
        );
        assert_eq!(
            outcome.lines,
            Some(vec![
                "the shared helper runs.".to_string(),
                "Per-operation wrappers select arguments".to_string()
            ])
        );
        assert_eq!(summary(&outcome), vec![(ViolationKind::Semicolon, true)]);
    }

    #[test]
    fn a_rewritten_semicolon_breaks_the_line_when_the_sentences_do_not_fit() {
        let outcome = reflow(
            &["run the whole pipeline once; then check the result of every single step"],
            40,
        );
        assert_eq!(
            outcome.lines,
            Some(vec![
                "run the whole pipeline once.".to_string(),
                "Then check the result of every single step".to_string()
            ])
        );
    }

    #[test]
    fn semicolon_at_line_end_capitalizes_next_line() {
        let outcome = reflow(&["Do this first;", "then do that."], 120);
        assert_eq!(
            outcome.lines,
            Some(vec!["Do this first.".to_string(), "Then do that.".to_string()])
        );
    }

    #[test]
    fn semicolon_refusals_are_reported_as_unfixable() {
        for text in [
            "(a; b) c d",
            "call foo(); then check",
            "x y; snake_case wins",
            "run it; npm handles it",
            "ends with one;",
        ] {
            let outcome = reflow(&[text], 120);
            assert_eq!(outcome.lines, None, "{text}");
            assert_eq!(summary(&outcome), vec![(ViolationKind::Semicolon, false)], "{text}");
        }
    }

    #[test]
    fn semicolon_before_atoms_and_capitals_needs_no_capitalization() {
        let outcome = reflow(&["x y; `y` wins"], 120);
        assert_eq!(outcome.lines, Some(vec!["x y.".to_string(), "`y` wins".to_string()]));
        let outcome = reflow(&["x y; Foo wins"], 120);
        assert_eq!(outcome.lines, Some(vec!["x y.".to_string(), "Foo wins".to_string()]));
    }

    #[test]
    fn inline_atom_midword_backticks_keeps_content() {
        let source = "Use pre`foo; bar`post in the example.\n";
        let formatted = crate::format(source, crate::FileKind::Markdown, &FormatOptions::default());
        assert_eq!(formatted.fixed_text.as_deref().unwrap_or(source), source);
        assert_eq!(formatted.violations, [] as [Violation; 0]);
    }

    #[test]
    fn inline_atom_code_span_crossing_a_line_break_keeps_content() {
        let source = "Use `foo;\nbar` in the example.\n";
        let formatted = crate::format(source, crate::FileKind::Markdown, &FormatOptions::default());
        assert_eq!(formatted.fixed_text.as_deref().unwrap_or(source), source);
        assert_eq!(formatted.violations, [] as [Violation; 0]);
    }

    #[test]
    fn inline_atom_html_character_references_keep_their_semicolon() {
        for reference in ["&amp;", "&#38;", "&#x26;", "&#X26;", "A&amp;"] {
            let source = format!("The label contains {reference} beside another label.\n");
            let formatted = crate::format(&source, crate::FileKind::Markdown, &FormatOptions::default());
            assert_eq!(
                formatted.fixed_text.as_deref().unwrap_or(&source),
                source,
                "{reference}"
            );
            assert_eq!(formatted.violations, [] as [Violation; 0]);
        }
    }

    #[test]
    fn semicolon_inside_code_span_is_ignored() {
        let outcome = reflow(&["run `a; b` now"], 120);
        assert_eq!(outcome.lines, None);
        assert_eq!(outcome.violations, [] as [Violation; 0]);
    }

    #[test]
    fn an_html_reference_inside_quotes_is_not_reported_as_a_semicolon() {
        let outcome = reflow(&["the key is \"Tietokoneet &amp; tabletit\" in the source data"], 120);
        assert_eq!(outcome.lines, None);
        assert_eq!(outcome.violations, [] as [Violation; 0]);
    }

    #[test]
    fn a_dash_becomes_a_period_and_a_new_sentence() {
        let outcome = reflow(&["the form stays clean — save is disabled until an edit"], 120);
        assert_eq!(
            outcome.lines,
            Some(vec![
                "the form stays clean.".to_string(),
                "Save is disabled until an edit".to_string()
            ])
        );
        assert_eq!(summary(&outcome), vec![(ViolationKind::EmDash, true)]);
        assert_eq!(
            outcome.violations.first().map(|violation| violation.message.as_ref()),
            Some("dash replaced with a period and a new sentence")
        );
    }

    #[test]
    fn every_dash_spelling_starts_a_new_sentence() {
        for text in [
            "the form stays clean — save is disabled now",
            "the form stays clean—save is disabled now",
            "the form stays clean -- save is disabled now",
            "the form stays clean – save is disabled now",
        ] {
            assert_eq!(
                reflow(&[text], 120).lines,
                Some(vec![
                    "the form stays clean.".to_string(),
                    "Save is disabled now".to_string()
                ]),
                "{text}"
            );
        }
    }

    #[test]
    fn a_rewritten_dash_breaks_the_line_when_the_sentences_do_not_fit() {
        let outcome = reflow(&["the form stays clean — save is disabled until an edit"], 30);
        assert_eq!(
            outcome.lines,
            Some(vec![
                "the form stays clean.".to_string(),
                "Save is disabled until an edit".to_string()
            ])
        );
    }

    #[test]
    fn both_dashes_of_a_pair_that_opens_with_a_clause_word_are_decided_together() {
        let clause = reflow(&["The cache — which is rebuilt every night — stays small."], 120);
        assert_eq!(clause.lines, None);
        assert!(clause.violations.iter().all(|violation| !violation.fixable));
        let phrase = reflow(&["The cache — and the index with it — stays small."], 120);
        assert_eq!(
            phrase.lines,
            Some(vec!["The cache, and the index with it, stays small.".to_string()])
        );
    }

    #[test]
    fn a_dash_becomes_a_colon_before_a_word_that_stays_lowercase() {
        let options = FormatOptions {
            preserve_lowercase: vec!["npm".to_string()],
            ..FormatOptions::with_width(120)
        };
        let outcome = reflow_paragraph(
            &paragraph(&["the runner — npm handles the install step"], ""),
            &options,
            true,
        );
        assert_eq!(
            outcome.lines,
            Some(vec!["the runner: npm handles the install step".to_string()])
        );
    }

    #[test]
    fn a_dash_becomes_a_period_before_text_that_needs_no_capital() {
        let outcome = reflow(&["the counter — 42 items were found in the archive"], 120);
        assert_eq!(
            outcome.lines,
            Some(vec![
                "the counter.".to_string(),
                "42 items were found in the archive".to_string()
            ])
        );
    }

    #[test]
    fn a_semicolon_after_a_closing_bracket_is_rewritten() {
        let outcome = reflow(&["the first value (the total) is read; the second one is ignored"], 120);
        assert_eq!(
            outcome.lines,
            Some(vec![
                "the first value (the total) is read.".to_string(),
                "The second one is ignored".to_string()
            ])
        );
    }

    #[test]
    fn a_stray_bracket_does_not_decide_the_semicolons_around_it() {
        // Only the brackets that pair up count,
        // so an unclosed opener does not make the rest of the line unrewritable
        // and an unmatched closer does not cancel a real group.
        let outcome = reflow(&["see the note (item two; the rest is ignored"], 120);
        assert_eq!(
            outcome.lines,
            Some(vec![
                "see the note (item two.".to_string(),
                "The rest is ignored".to_string()
            ])
        );
        let outcome = reflow(&["see b) (item two; the rest is ignored)"], 120);
        assert_eq!(outcome.lines, None);
        assert_eq!(summary(&outcome), vec![(ViolationKind::Semicolon, false)]);
    }

    #[test]
    fn a_semicolon_inside_a_short_parenthetical_becomes_a_comma() {
        for (text, expected) in [
            (
                "`./deploy.sh --plan-only --image-digest sha256:<64-hex>` (default mode; never pushes images).",
                "`./deploy.sh --plan-only --image-digest sha256:<64-hex>` (default mode, never pushes images).",
            ),
            (
                "`session_ttl_secs`: `3600` (optional; `null` requires `allow_unbounded_session_ttl: true`).",
                "`session_ttl_secs`: `3600` (optional, `null` requires `allow_unbounded_session_ttl: true`).",
            ),
        ] {
            let outcome = reflow(&[text], 120);
            assert_eq!(outcome.lines, Some(vec![expected.to_string()]), "{text}");
            assert_eq!(summary(&outcome), vec![(ViolationKind::Semicolon, true)], "{text}");
            assert_eq!(
                outcome.violations.first().map(|violation| violation.message.as_ref()),
                Some("semicolon replaced with a comma"),
                "{text}"
            );
            let second = reflow(&[expected], 120);
            assert_eq!(second.lines, None, "{expected}");
            assert!(second.violations.is_empty(), "{expected}: {:?}", second.violations);
        }
    }

    #[test]
    fn a_standalone_parenthetical_sentence_splits_at_its_semicolon() {
        let outcome = reflow(&["Note (First check passes; second check warns.)"], 120);
        let expected = "Note (First check passes. Second check warns.)";
        assert_eq!(outcome.lines, Some(vec![expected.to_string()]));
        assert_eq!(summary(&outcome), vec![(ViolationKind::Semicolon, true)]);
        assert_eq!(
            outcome.violations.first().map(|violation| violation.message.as_ref()),
            Some("semicolon replaced with a period and a new sentence")
        );
        let second = reflow(&[expected], 120);
        assert_eq!(second.lines, None);
        assert!(second.violations.is_empty(), "{:?}", second.violations);
    }

    #[test]
    fn parenthetical_semicolons_that_are_unsafe_stay_unfixable() {
        for text in [
            "pair notation (a; b) stays untouched",
            "super comma (alpha, beta; gamma delta) stays untouched",
            "finite verb (default mode; it is skipped) stays untouched",
            "nested group (outer (inner; rest) tail) stays untouched",
            "multiple semicolons (first mode; second mode; third mode) stay untouched",
            "square brackets [first mode; second mode] stay untouched",
            "curly braces {first mode; second mode} stay untouched",
            "quoted phrase \"first mode; second mode\" stays untouched",
        ] {
            let outcome = reflow(&[text], 120);
            assert_eq!(outcome.lines, None, "{text}");
            assert!(
                !outcome.violations.is_empty()
                    && outcome
                        .violations
                        .iter()
                        .all(|violation| violation.kind == ViolationKind::Semicolon && !violation.fixable),
                "{text}: {:?}",
                outcome.violations
            );
        }
    }

    #[test]
    fn a_dash_becomes_a_colon_around_a_name() {
        for (text, expected) in [
            (
                "the counter — snake_case_name holds the total",
                "the counter: snake_case_name holds the total",
            ),
            (
                "\"a_file.mp4\" — index 29 of the list",
                "\"a_file.mp4\": index 29 of the list",
            ),
            (
                "`primaryValue` — the form renders the target",
                "`primaryValue`: the form renders the target",
            ),
            (
                "\"PhotoLabs\" — lowercase s after the name",
                "\"PhotoLabs\": lowercase s after the name",
            ),
        ] {
            let outcome = reflow(&[text], 120);
            assert_eq!(outcome.lines, Some(vec![expected.to_string()]), "{text}");
            assert_eq!(
                outcome.violations.first().map(|violation| violation.message.as_ref()),
                Some("dash replaced with a colon"),
                "{text}"
            );
        }
    }

    #[test]
    fn a_dash_stays_a_comma_where_a_new_sentence_would_read_wrong() {
        // A pair encloses a short phrase, a clause word carries the sentence on,
        // a single word trails it, and brackets hold a whole aside.
        for (text, expected) in [
            (
                "the value — a plain integer — is read",
                "the value, a plain integer, is read",
            ),
            ("it uses a semicolon — and a dash", "it uses a semicolon, and a dash"),
            ("the parser is fast — really", "the parser is fast, really"),
            ("the parser (fast — really) wins", "the parser (fast, really) wins"),
            ("the value, — a plain integer", "the value, a plain integer"),
        ] {
            assert_eq!(reflow(&[text], 120).lines, Some(vec![expected.to_string()]), "{text}");
        }
    }

    #[test]
    fn a_dash_pair_enclosing_a_clause_is_left_unfixable() {
        // The enclosed span carries its own verb, "was", so it reads as a full clause rather than a short aside,
        // and only a comma splice comes from joining two clauses with commas,
        // so the pair is left for a person to reword instead of being rewritten to a pair of commas.
        let outcome = reflow(&["the value — it was miscomputed — is read"], 120);
        assert_eq!(outcome.lines, None);
        assert_eq!(
            summary(&outcome),
            vec![(ViolationKind::EmDash, false), (ViolationKind::EmDash, false)]
        );
        assert!(
            outcome
                .violations
                .iter()
                .all(|violation| violation.message.contains("reads as its own clause")),
            "{:?}",
            outcome.violations
        );
    }

    #[test]
    fn ranges_flags_and_edge_dashes_are_left_alone() {
        assert_eq!(reflow(&["pages 1–5 and --flag"], 120).lines, None);
        let outcome = reflow(&["— quoted text here"], 120);
        assert_eq!(outcome.lines, None);
        assert_eq!(summary(&outcome), vec![(ViolationKind::EmDash, false)]);
    }

    #[test]
    fn disabled_rules_skip_rewording() {
        let options = FormatOptions {
            rules: RuleSet {
                semicolon: false,
                em_dash: false,
                ..RuleSet::ALL
            },
            ..FormatOptions::with_width(120)
        };
        let outcome = reflow_paragraph(&paragraph(&["a; b — c"], ""), &options, true);
        assert_eq!(outcome.lines, None);
        assert_eq!(outcome.violations, [] as [Violation; 0]);
    }

    #[test]
    fn capitalize_handles_unicode_and_empty() {
        assert_eq!(capitalize("ääkkönen"), "Ääkkönen");
        assert_eq!(capitalize(""), "");
        assert_eq!(capitalize("x"), "X");
    }
}

#[cfg(test)]
mod test_sentence_merge {
    use super::super::reflow::reflow_paragraph;
    use super::*;
    use crate::test_helpers::*;

    #[test]
    fn a_joined_sentence_is_re_broken_at_its_best_boundary() {
        let lines = [
            "Parse reads the header from the input and returns the parsed struct, and it reports an error",
            "when the input is",
            "truncated.",
        ];
        let outcome = reflow_paragraph(&paragraph(&lines, "// "), &FormatOptions::with_width(120), true);
        assert_eq!(
            outcome.lines,
            Some(vec![
                "Parse reads the header from the input and returns the parsed struct,".to_string(),
                "and it reports an error when the input is truncated.".to_string(),
            ]),
            "the whole sentence should be re-broken before the conjunction"
        );
    }

    #[test]
    fn a_sentence_that_has_its_own_line_is_kept_on_it() {
        let lines = ["Use the default width for now.", "default width"];
        let outcome = reflow_paragraph(&paragraph(&lines, "// "), &FormatOptions::with_width(120), true);
        assert_eq!(
            outcome.lines, None,
            "a line ending a sentence must not absorb the next line"
        );
    }

    #[test]
    fn a_hard_break_stops_the_merge() {
        let mut paragraph = paragraph(&["text that continues", "onto the next line"], "");
        paragraph.hard_breaks = vec![HardBreak::Spaces, HardBreak::None];
        let outcome = reflow_paragraph(&paragraph, &FormatOptions::with_width(120), true);
        assert_eq!(outcome.lines, None);
    }

    #[test]
    fn short_sentences_on_their_own_lines_survive_a_join_elsewhere() {
        let lines = [
            "First sentence.",
            "Second sentence.",
            "A third sentence that was wrapped in the",
            "middle of a clause.",
        ];
        let outcome = reflow(&lines, 120);
        assert_eq!(
            outcome.lines,
            Some(vec![
                "First sentence.".to_string(),
                "Second sentence.".to_string(),
                "A third sentence that was wrapped in the middle of a clause.".to_string(),
            ]),
            "only the wrapped sentence should be joined"
        );
    }
}

#[cfg(test)]
mod test_fixture_coverage {
    use super::*;
    use crate::test_helpers::*;

    #[test]
    fn every_finite_verb_marker_appears_in_a_fixture() {
        assert_fixtures_contain(FINITE_VERB_MARKERS, "FINITE_VERB_MARKERS");
    }

    #[test]
    fn every_dash_form_appears_in_a_fixture() {
        assert_fixtures_contain(&[" — ", " – ", " -- "], "dash");
    }
}

#[cfg(test)]
mod test_rewording_mutation_gaps {
    use super::super::tokenizer::tokenize_line;
    use super::*;

    #[test]
    fn helper_predicates_cover_paren_sentences_quotes_code_words_and_capitalization() {
        let open_cap = tokenize_line("(Hello", 0, false);
        let open_lower = tokenize_line("(hello", 0, false);
        let plain_cap = tokenize_line("Hello", 0, false);
        assert!(starts_sentence_inside_paren(&open_cap[0]));
        assert!(!starts_sentence_inside_paren(&open_lower[0]));
        assert!(!starts_sentence_inside_paren(&plain_cap[0]));

        let close_period = tokenize_line("done.)", 0, false);
        let close_plain = tokenize_line("done)", 0, false);
        assert!(ends_sentence_inside_paren(&close_period[0]));
        assert!(!ends_sentence_inside_paren(&close_plain[0]));

        let quoted = tokenize_line("\"word\"", 0, false);
        let left_only = tokenize_line("\"word", 0, false);
        let right_only = tokenize_line("word\"", 0, false);
        assert!(is_quoted(&quoted[0]));
        assert!(!is_quoted(&left_only[0]));
        assert!(!is_quoted(&right_only[0]));

        let arrow = Token::word("a->b", 0);
        let path_word = Token::word("foo::bar", 0);
        let plain_word = Token::word("plain", 0);
        assert!(looks_like_code(&arrow));
        assert!(looks_like_code(&path_word));
        assert!(!looks_like_code(&plain_word));

        let options = FormatOptions::with_width(80);
        let word = tokenize_line("hello", 0, false);
        let number = tokenize_line("123", 0, false);
        let ident = Token::new(
            std::borrow::Cow::Borrowed(""),
            std::borrow::Cow::Borrowed("snake_case"),
            std::borrow::Cow::Borrowed(""),
            TokenKind::Identifier,
            0,
        );
        assert_eq!(capitalize_token(&word[0], &options), Some("Hello".to_string()));
        assert_eq!(capitalize_token(&number[0], &options), None);
        assert_eq!(capitalize_token(&ident, &options), None);
    }

    #[test]
    fn parenthetical_semicolon_handles_sentence_pair_and_short_bracket_refusal() {
        let options = FormatOptions::with_width(80);
        // Capitalized sentence inside parentheses ending with period turns `;` into a sentence split.
        let sentence_paren = format_prose("(First sentence; second sentence.)", &options);
        assert_eq!(sentence_paren.as_deref(), Some("(First sentence. Second sentence.)"));

        // Lowercase start inside parentheses with period becomes a comma instead of a sentence split.
        assert_eq!(
            format_prose("(first item; second item.)", &options).as_deref(),
            Some("(first item, second item.)")
        );

        // Square brackets (not parentheses) keep the semicolon refused.
        assert_eq!(format_prose("[alpha; beta; gamma]", &options), None);

        // Short parenthetical with fewer than MIN_PARENTHETICAL_TOKENS tokens refuses comma rewrite.
        assert_eq!(format_prose("(alpha; beta)", &options), None);
    }

    fn format_prose(line: &str, options: &FormatOptions) -> Option<String> {
        let paragraph = crate::test_helpers::paragraph(&[line], "");
        crate::reflow::reflow_paragraph(&paragraph, options, true)
            .lines
            .map(|lines| lines.join("\n"))
    }
}
