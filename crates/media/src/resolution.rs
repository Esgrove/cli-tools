//! Video resolution parsing and labelling.
//!
//! Defines the `Resolution` type, matches it against known resolutions with a small tolerance,
//! and produces labels such as "1080p" for file names.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::sync::LazyLock;

use regex::Regex;

const RESOLUTION_TOLERANCE: f32 = 0.025;
const KNOWN_RESOLUTIONS: &[(u32, u32)] = &[
    (640, 480),
    (720, 480),
    (720, 540),
    (960, 540),
    (720, 544),
    (720, 576),
    (800, 600),
    (1280, 720),
    (1920, 1080),
    (2560, 1440),
    (3840, 2160),
];
const FUZZY_RESOLUTIONS: [ResolutionMatch; KNOWN_RESOLUTIONS.len()] = precalculate_fuzzy_resolutions();
/// Dimension values with the three or four digits that `RE_FULL_RESOLUTION` matches.
const FULL_RESOLUTION_DIMENSION_RANGE: std::ops::RangeInclusive<u32> = 100..=9999;

/// Regex pattern for detecting full dimension resolution formats in filenames.
///
/// Matches only full dimension formats (`WIDTHxHEIGHT`) with optional "Vertical" prefix.
/// The dot after "Vertical" is optional to match both "Vertical.1920x1080" and "Vertical1920x1080".
/// Does NOT match short labels like "1080p", "720p", etc.
///
/// Pattern breakdown:
/// - `(?:Vertical\.?)?` - Optional "Vertical" prefix with optional dot (non-capturing)
/// - `\d{3,4}x\d{3,4}` - Full dimensions: 3-4 digits, 'x', 3-4 digits
///
/// Examples:
/// - Matches: `1920x1080`, `640x480`, `Vertical.1080x1920`, `Vertical1080x1920`
/// - Does not match: `1080p`, `720p`, `1920-1080`, `12x34` (too few digits)
static RE_FULL_RESOLUTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:Vertical\.?)?\d{3,4}x\d{3,4}\b").expect("Failed to create full resolution regex")
});

/// Regex pattern for detecting standard resolution labels (p-labels) in filenames.
///
/// Matches standard resolution labels (480p, 540p, 544p, 576p, 600p, 720p, 1080p, 1440p, 2160p)
/// with optional "Vertical." prefix.
///
/// Pattern breakdown:
/// - `(?:Vertical\.)?` - Optional "Vertical." prefix (non-capturing)
/// - `(?:480p|540p|544p|576p|600p|720p|1080p|1440p|2160p)` - Known resolution labels
///
/// Examples:
/// - Matches: `1080p`, `720p`, `Vertical.720p`, `Vertical.1080p`
/// - Does not match: `1920x1080`, `1080`, `360p` (unknown label)
static RE_P_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:Vertical\.)?(?:480p|540p|544p|576p|600p|720p|1080p|1440p|2160p)\b")
        .expect("Failed to create p-label regex")
});

/// Cache of resolution-specific regexes for known resolutions.
///
/// This cache stores pre-compiled regexes for common resolutions to avoid repeated regex compilation.
/// The key is (width, height) and the value is a regex that matches
/// that specific resolution in either orientation (`WxH` or `HxW`) with optional "Vertical" prefix.
static RESOLUTION_REGEX_CACHE: LazyLock<HashMap<(u32, u32), Regex>> = LazyLock::new(|| {
    let mut cache = HashMap::new();
    for &(width, height) in KNOWN_RESOLUTIONS {
        let pattern = if width == height {
            format!(r"(?i)\b(?:Vertical\.?)?{width}x{height}\b")
        } else {
            format!(r"(?i)\b(?:Vertical\.?)?(?:{width}x{height}|{height}x{width})\b")
        };
        if let Ok(regex) = Regex::new(&pattern) {
            cache.insert((width, height), regex);
        }
    }
    cache
});

/// Video resolution represented as width and height in pixels.
#[derive(Debug, Clone, Copy, Hash, Ord, PartialOrd, Eq, PartialEq)]
pub struct Resolution {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

/// A fuzzy resolution match with tolerance ranges for width and height.
///
/// Used to classify resolutions that are close to a known standard
/// (e.g. 1918x1078 matches 1080p within tolerance).
#[derive(Copy, Clone, Debug)]
struct ResolutionMatch {
    /// The height value used in the label (e.g. 1080 for "1080p").
    /// Target height in pixels, used for the `<height>p` label.
    label_height: u32,
    /// Target width in pixels for choosing the closest match when tolerance boxes overlap.
    target_width: u32,
    /// Acceptable width range `(min, max)` for this resolution.
    width_range: (u32, u32),
    /// Acceptable height range `(min, max)` for this resolution.
    height_range: (u32, u32),
}

impl Resolution {
    /// Create a new resolution with the given width and height in pixels.
    #[must_use]
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    /// Create a resolution from optional width and height values.
    /// Returns `None` if either value is missing.
    #[must_use]
    pub const fn from_options(width: Option<u32>, height: Option<u32>) -> Option<Self> {
        match (width, height) {
            (Some(width), Some(height)) => Some(Self::new(width, height)),
            _ => None,
        }
    }

    /// Return the total number of pixels (width × height).
    #[must_use]
    pub const fn pixel_count(&self) -> u64 {
        self.width as u64 * self.height as u64
    }

    /// Returns true if the resolution is landscape (width >= height).
    #[must_use]
    pub const fn is_landscape(&self) -> bool {
        self.width >= self.height
    }

    /// Return the aspect ratio as width divided by height.
    #[must_use]
    pub fn aspect_ratio(&self) -> f64 {
        if self.height == 0 {
            return 0.0;
        }
        f64::from(self.width) / f64::from(self.height)
    }

    /// Returns true if width or height is smaller than the given limit.
    #[must_use]
    pub const fn is_smaller_than(&self, limit: u32) -> bool {
        self.width < limit || self.height < limit
    }

    /// Return a labeled string, prefixed with `Vertical.` for portrait resolutions.
    ///
    /// Landscape and square resolutions return `WIDTHxHEIGHT`.
    /// Portrait resolutions return `Vertical.WIDTHxHEIGHT`.
    ///
    /// This is the simple dimension-based format without fuzzy resolution matching.
    /// Use [`label()`](Self::label) for standard resolution labels like `1080p`.
    #[must_use]
    pub fn to_labeled_string(&self) -> String {
        if self.is_landscape() {
            self.to_string()
        } else {
            format!("Vertical.{self}")
        }
    }

    /// Get a regex that matches this specific resolution's full dimension format.
    ///
    /// For known resolutions (defined in `KNOWN_RESOLUTIONS`), returns a cached pre-compiled regex.
    /// For unknown resolutions, compiles a new regex on demand.
    ///
    /// The regex matches the resolution in either orientation (`WxH` or `HxW`)
    /// with optional "Vertical" prefix (dot after "Vertical" is optional).
    ///
    /// # Examples
    ///
    /// ```
    /// use cli_tools_media::Resolution;
    ///
    /// let res = Resolution::new(1920, 1080);
    /// let regex = res.dimension_regex().expect("Failed to create regex");
    /// assert!(regex.is_match("video.1920x1080.mp4"));
    /// assert!(regex.is_match("video.1080x1920.mp4")); // Flipped orientation
    /// assert!(regex.is_match("video.Vertical.1080x1920.mp4"));
    /// assert!(!regex.is_match("video.2560x1440.mp4")); // Different resolution
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if the regex pattern cannot be compiled (should be rare).
    pub fn dimension_regex(&self) -> anyhow::Result<Cow<'static, Regex>> {
        // Try to get from cache first
        if let Some(regex) = RESOLUTION_REGEX_CACHE.get(&(self.width, self.height)) {
            return Ok(Cow::Borrowed(regex));
        }

        // Not in cache, create a new regex
        let pattern = if self.width == self.height {
            format!(r"(?i)\b(?:Vertical\.?)?{}x{}\b", self.width, self.height)
        } else {
            format!(
                r"(?i)\b(?:Vertical\.?)?(?:{}x{}|{}x{})\b",
                self.width, self.height, self.height, self.width
            )
        };
        let regex = Regex::new(&pattern)?;
        Ok(Cow::Owned(regex))
    }

    /// Remove every full dimension format of this resolution from `name`.
    ///
    /// Removes the same matches as `dimension_regex`,
    /// in either orientation and with the optional "Vertical" prefix.
    /// Returns the name borrowed when nothing was removed.
    ///
    /// When both dimensions have three or four digits, every match is also a `full_resolution_regex` match,
    /// so a name without any full resolution skips compiling the regex of an uncached resolution.
    ///
    /// # Examples
    ///
    /// ```
    /// use cli_tools_media::Resolution;
    ///
    /// let resolution = Resolution::new(1920, 800);
    /// let cleaned = resolution.remove_dimensions("clip.800x1920.mp4").expect("Failed to create regex");
    /// assert_eq!(cleaned, "clip..mp4");
    /// assert_eq!(resolution.remove_dimensions("clip.mp4").expect("Failed to create regex"), "clip.mp4");
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if the regex pattern cannot be compiled (should be rare).
    pub fn remove_dimensions<'a>(&self, name: &'a str) -> anyhow::Result<Cow<'a, str>> {
        let full_resolution_digits = FULL_RESOLUTION_DIMENSION_RANGE.contains(&self.width)
            && FULL_RESOLUTION_DIMENSION_RANGE.contains(&self.height);
        if full_resolution_digits && !RE_FULL_RESOLUTION.is_match(name) {
            return Ok(Cow::Borrowed(name));
        }
        let regex = self.dimension_regex()?;
        match regex.replace_all(name, "") {
            Cow::Borrowed(_) => Ok(Cow::Borrowed(name)),
            Cow::Owned(cleaned) => Ok(Cow::Owned(cleaned)),
        }
    }

    /// Return a human-readable resolution label like `1080p` or `Vertical.720p`.
    ///
    /// Tries exact matches first, then falls back to fuzzy matching within tolerance.
    /// If no known resolution matches, returns the full `WIDTHxHEIGHT` string
    /// (prefixed with `Vertical.` for portrait resolutions).
    #[must_use]
    pub fn label(&self) -> Cow<'static, str> {
        if self.width < self.height {
            // Vertical video
            match (self.width, self.height) {
                (480, 640 | 720) => Cow::Borrowed("Vertical.480p"),
                (540, 720 | 960) => Cow::Borrowed("Vertical.540p"),
                (544, 720) => Cow::Borrowed("Vertical.544p"),
                (576, 720) => Cow::Borrowed("Vertical.576p"),
                (600, 800) => Cow::Borrowed("Vertical.600p"),
                (720, 1280) => Cow::Borrowed("Vertical.720p"),
                (1080, 1920) => Cow::Borrowed("Vertical.1080p"),
                (1440, 2560) => Cow::Borrowed("Vertical.1440p"),
                (2160, 3840) => Cow::Borrowed("Vertical.2160p"),
                _ => label_fuzzy_vertical(*self),
            }
        } else {
            // Horizontal video
            match (self.width, self.height) {
                (640 | 720, 480) => Cow::Borrowed("480p"),
                (720 | 960, 540) => Cow::Borrowed("540p"),
                (720, 544) => Cow::Borrowed("544p"),
                (720, 576) => Cow::Borrowed("576p"),
                (800, 600) => Cow::Borrowed("600p"),
                (1280, 720) => Cow::Borrowed("720p"),
                (1920, 1080) => Cow::Borrowed("1080p"),
                (2560, 1440) => Cow::Borrowed("1440p"),
                (3840, 2160) => Cow::Borrowed("2160p"),
                _ => label_fuzzy_horizontal(*self),
            }
        }
    }

    /// Get a reference to the static regex pattern for full resolution dimension formats.
    ///
    /// This regex matches only full dimension formats like `WIDTHxHEIGHT` (e.g., 1920x1080, 640x480)
    /// with optional "Vertical." prefix. It does NOT match short labels like "1080p", "720p", etc.
    ///
    /// Dimensions must be 3-4 digits each.
    /// The pattern is case-insensitive and uses word boundaries to prevent partial matches.
    ///
    /// # Examples
    ///
    /// ```
    /// use cli_tools_media::Resolution;
    ///
    /// let regex = Resolution::full_resolution_regex();
    /// assert!(regex.is_match("video.1920x1080.mp4"));
    /// assert!(regex.is_match("video.Vertical.1080x1920.mp4"));
    /// assert!(!regex.is_match("video.1080p.mp4")); // Short label, not matched
    /// assert!(!regex.is_match("video.12x34.mp4")); // Too few digits
    /// ```
    #[must_use]
    pub fn full_resolution_regex() -> &'static Regex {
        &RE_FULL_RESOLUTION
    }

    /// Get a reference to the static regex pattern for standard resolution p-labels.
    ///
    /// This regex matches only standard resolution labels (480p, 540p, 544p, 576p, 600p, 720p, 1080p, 1440p, 2160p)
    /// with optional "Vertical." prefix. It does NOT match full dimension formats like "1920x1080".
    ///
    /// The pattern is case-insensitive and uses word boundaries to prevent partial matches.
    ///
    /// # Examples
    ///
    /// ```
    /// use cli_tools_media::Resolution;
    ///
    /// let regex = Resolution::p_label_regex();
    /// assert!(regex.is_match("video.1080p.mp4"));
    /// assert!(regex.is_match("video.Vertical.720p.mp4"));
    /// assert!(!regex.is_match("video.1920x1080.mp4")); // Full format, not matched
    /// assert!(!regex.is_match("video.360p.mp4")); // Unknown label
    /// ```
    #[must_use]
    pub fn p_label_regex() -> &'static Regex {
        &RE_P_LABEL
    }
}

impl fmt::Display for Resolution {
    /// Format the resolution as `WIDTHxHEIGHT`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

impl fmt::Display for ResolutionMatch {
    /// Format as `<height>p: width <range>, height <range>` for debug output.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}p: width {:?}, height {:?}",
            self.label_height, self.width_range, self.height_range
        )
    }
}

/// Print all precalculated fuzzy resolution ranges to stdout for debugging.
pub fn print_fuzzy_resolution_ranges() {
    println!("Fuzzy resolution ranges:");
    for res in &FUZZY_RESOLUTIONS {
        println!("  {res}");
    }
}

/// Attempt fuzzy matching for vertical (portrait) video resolutions.
///
/// Picks the closest matching known resolution when tolerance ranges overlap,
/// and falls back to the full labeled resolution string if no fuzzy match is found.
fn label_fuzzy_vertical(resolution: Resolution) -> Cow<'static, str> {
    if let Some(best_height) = closest_fuzzy_label_height(resolution.height, resolution.width) {
        return Cow::Owned(format!("Vertical.{best_height}p"));
    }
    Cow::Owned(resolution.to_labeled_string())
}

/// Attempt fuzzy matching for horizontal (landscape) video resolutions.
///
/// Picks the closest matching known resolution when tolerance ranges overlap,
/// and falls back to the full labeled resolution string if no fuzzy match is found.
fn label_fuzzy_horizontal(resolution: Resolution) -> Cow<'static, str> {
    if let Some(best_height) = closest_fuzzy_label_height(resolution.width, resolution.height) {
        return Cow::Owned(format!("{best_height}p"));
    }
    Cow::Owned(resolution.to_labeled_string())
}

/// Return the label height of the closest matching known resolution within tolerance.
fn closest_fuzzy_label_height(long_edge: u32, short_edge: u32) -> Option<u32> {
    FUZZY_RESOLUTIONS
        .iter()
        .filter(|candidate| {
            long_edge >= candidate.width_range.0
                && long_edge <= candidate.width_range.1
                && short_edge >= candidate.height_range.0
                && short_edge <= candidate.height_range.1
        })
        .min_by_key(|candidate| {
            long_edge.abs_diff(candidate.target_width) + short_edge.abs_diff(candidate.label_height)
        })
        .map(|candidate| candidate.label_height)
}

/// Precalculate fuzzy resolution match ranges for all known resolutions at compile time.
#[expect(
    clippy::indexing_slicing,
    reason = "both arrays have the same compile-time length and the loop bounds-checks the index"
)]
const fn precalculate_fuzzy_resolutions() -> [ResolutionMatch; KNOWN_RESOLUTIONS.len()] {
    let mut out = [ResolutionMatch {
        label_height: 0,
        target_width: 0,
        width_range: (0, 0),
        height_range: (0, 0),
    }; KNOWN_RESOLUTIONS.len()];
    let mut index = 0;
    while index < KNOWN_RESOLUTIONS.len() {
        let (width, height) = KNOWN_RESOLUTIONS[index];
        out[index] = ResolutionMatch {
            label_height: height,
            target_width: width,
            width_range: compute_bounds(width),
            height_range: compute_bounds(height),
        };
        index += 1;
    }
    out
}

/// Compute the lower and upper tolerance bounds for a resolution dimension.
///
/// Returns `(min, max)` where the bounds are `resolution ± (resolution * RESOLUTION_TOLERANCE)`.
const fn compute_bounds(res: u32) -> (u32, u32) {
    let tolerance = (res as f32 * RESOLUTION_TOLERANCE) as u32;
    let min = res.saturating_sub(tolerance);
    let max = res.saturating_add(tolerance);
    (min, max)
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod test_resolution_new {
    use super::*;

    #[test]
    fn creates_resolution_with_correct_dimensions() {
        let resolution = Resolution::new(1920, 1080);
        assert_eq!(resolution.width, 1920);
        assert_eq!(resolution.height, 1080);
    }

    #[test]
    fn creates_with_zero_dimensions() {
        let resolution = Resolution::new(0, 0);
        assert_eq!(resolution.width, 0);
        assert_eq!(resolution.height, 0);
    }

    #[test]
    fn creates_with_max_u32() {
        let resolution = Resolution::new(u32::MAX, u32::MAX);
        assert_eq!(resolution.width, u32::MAX);
        assert_eq!(resolution.height, u32::MAX);
    }

    #[test]
    fn creates_with_asymmetric_dimensions() {
        let resolution = Resolution::new(7680, 4320);
        assert_eq!(resolution.width, 7680);
        assert_eq!(resolution.height, 4320);
    }
}

#[cfg(test)]
mod test_resolution_from_options {
    use super::*;

    #[test]
    fn both_present() {
        let resolution = Resolution::from_options(Some(1920), Some(1080));
        let resolution = resolution.expect("should have resolution");
        assert_eq!(resolution.width, 1920);
        assert_eq!(resolution.height, 1080);
    }

    #[test]
    fn width_missing() {
        assert!(Resolution::from_options(None, Some(1080)).is_none());
    }

    #[test]
    fn height_missing() {
        assert!(Resolution::from_options(Some(1920), None).is_none());
    }

    #[test]
    fn both_missing() {
        assert!(Resolution::from_options(None, None).is_none());
    }
}

#[cfg(test)]
mod test_resolution_pixel_count {
    use super::*;

    #[test]
    fn standard_1080p() {
        let resolution = Resolution::new(1920, 1080);
        assert_eq!(resolution.pixel_count(), 1920 * 1080);
    }

    #[test]
    fn zero_dimensions() {
        let resolution = Resolution::new(0, 0);
        assert_eq!(resolution.pixel_count(), 0);
    }

    #[test]
    fn single_pixel() {
        let resolution = Resolution::new(1, 1);
        assert_eq!(resolution.pixel_count(), 1);
    }

    #[test]
    fn large_resolution() {
        let resolution = Resolution::new(7680, 4320);
        assert_eq!(resolution.pixel_count(), 7680 * 4320);
    }
}

#[cfg(test)]
mod test_resolution_is_landscape {
    use super::*;

    #[test]
    fn landscape() {
        assert!(Resolution::new(1920, 1080).is_landscape());
    }

    #[test]
    fn portrait() {
        assert!(!Resolution::new(1080, 1920).is_landscape());
    }

    #[test]
    fn square() {
        assert!(Resolution::new(1080, 1080).is_landscape());
    }
}

#[cfg(test)]
mod test_resolution_aspect_ratio {
    use super::*;

    #[test]
    fn standard_16_9() {
        let ratio = Resolution::new(1920, 1080).aspect_ratio();
        assert!((ratio - 16.0 / 9.0).abs() < 0.01);
    }

    #[test]
    fn square() {
        let ratio = Resolution::new(1080, 1080).aspect_ratio();
        assert!((ratio - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn zero_height() {
        assert!((Resolution::new(1920, 0).aspect_ratio() - 0.0).abs() < f64::EPSILON);
    }
}

#[cfg(test)]
mod test_resolution_is_smaller_than {
    use super::*;

    #[test]
    fn width_below_limit() {
        let resolution = Resolution::new(400, 720);
        assert!(resolution.is_smaller_than(480));
    }

    #[test]
    fn height_below_limit() {
        let resolution = Resolution::new(720, 400);
        assert!(resolution.is_smaller_than(480));
    }

    #[test]
    fn both_below_limit() {
        let resolution = Resolution::new(320, 240);
        assert!(resolution.is_smaller_than(480));
    }

    #[test]
    fn both_above_limit() {
        let resolution = Resolution::new(1920, 1080);
        assert!(!resolution.is_smaller_than(480));
    }

    #[test]
    fn at_exact_limit() {
        let resolution = Resolution::new(480, 480);
        assert!(!resolution.is_smaller_than(480));
    }

    #[test]
    fn one_at_limit_one_below() {
        let resolution = Resolution::new(480, 479);
        assert!(resolution.is_smaller_than(480));
    }

    #[test]
    fn zero_limit() {
        let resolution = Resolution::new(100, 100);
        assert!(!resolution.is_smaller_than(0));
    }

    #[test]
    fn zero_resolution() {
        let resolution = Resolution::new(0, 0);
        assert!(resolution.is_smaller_than(1));
        assert!(!resolution.is_smaller_than(0));
    }

    #[test]
    fn large_limit() {
        let resolution = Resolution::new(3840, 2160);
        assert!(resolution.is_smaller_than(4000));
        assert!(!resolution.is_smaller_than(2160));
    }

    #[test]
    fn vertical_video_width_below() {
        let resolution = Resolution::new(360, 640);
        assert!(resolution.is_smaller_than(480));
    }

    #[test]
    fn vertical_video_both_above() {
        let resolution = Resolution::new(1080, 1920);
        assert!(!resolution.is_smaller_than(720));
    }

    #[test]
    fn max_u32_limit() {
        let resolution = Resolution::new(1920, 1080);
        assert!(resolution.is_smaller_than(u32::MAX));
    }

    #[test]
    fn one_dimension_at_limit() {
        let resolution = Resolution::new(720, 480);
        assert!(!resolution.is_smaller_than(480));
    }
}

#[cfg(test)]
mod test_resolution_display {
    use super::*;

    #[test]
    fn horizontal_resolution() {
        let resolution = Resolution::new(1920, 1080);
        assert_eq!(format!("{resolution}"), "1920x1080");
    }

    #[test]
    fn vertical_resolution() {
        let resolution = Resolution::new(1080, 1920);
        assert_eq!(format!("{resolution}"), "1080x1920");
    }

    #[test]
    fn square_resolution() {
        let resolution = Resolution::new(1080, 1080);
        assert_eq!(format!("{resolution}"), "1080x1080");
    }

    #[test]
    fn small_resolution() {
        let resolution = Resolution::new(320, 240);
        assert_eq!(format!("{resolution}"), "320x240");
    }

    #[test]
    fn resolution_4k() {
        let resolution = Resolution::new(3840, 2160);
        assert_eq!(format!("{resolution}"), "3840x2160");
    }

    #[test]
    fn resolution_8k() {
        let resolution = Resolution::new(7680, 4320);
        assert_eq!(format!("{resolution}"), "7680x4320");
    }

    #[test]
    fn ultrawide_resolution() {
        let resolution = Resolution::new(3440, 1440);
        assert_eq!(format!("{resolution}"), "3440x1440");
    }

    #[test]
    fn vertical_4k() {
        let resolution = Resolution::new(2160, 3840);
        assert_eq!(format!("{resolution}"), "2160x3840");
    }

    #[test]
    fn debug_format() {
        let resolution = Resolution::new(1920, 1080);
        let debug_str = format!("{resolution:?}");
        assert!(debug_str.contains("Resolution"));
        assert!(debug_str.contains("1920"));
        assert!(debug_str.contains("1080"));
    }
}

#[cfg(test)]
mod test_resolution_to_labeled_string {
    use super::*;

    #[test]
    fn horizontal_resolution() {
        let resolution = Resolution::new(1920, 1080);
        assert_eq!(resolution.to_labeled_string(), "1920x1080");
    }

    #[test]
    fn vertical_resolution() {
        let resolution = Resolution::new(1080, 1920);
        assert_eq!(resolution.to_labeled_string(), "Vertical.1080x1920");
    }

    #[test]
    fn square_resolution() {
        let resolution = Resolution::new(1080, 1080);
        assert_eq!(resolution.to_labeled_string(), "1080x1080");
    }

    #[test]
    fn small_resolution() {
        let resolution = Resolution::new(320, 240);
        assert_eq!(resolution.to_labeled_string(), "320x240");
    }

    #[test]
    fn vertical_4k() {
        let resolution = Resolution::new(2160, 3840);
        assert_eq!(resolution.to_labeled_string(), "Vertical.2160x3840");
    }
}

#[cfg(test)]
mod test_resolution_ordering {
    use super::*;

    #[test]
    fn lower_width_is_less() {
        let low = Resolution::new(1280, 720);
        let high = Resolution::new(1920, 1080);
        assert!(low < high);
    }

    #[test]
    fn same_width_lower_height_is_less() {
        let low = Resolution::new(1920, 1080);
        let high = Resolution::new(1920, 1440);
        assert!(low < high);
    }

    #[test]
    fn equal_resolutions() {
        let res1 = Resolution::new(1920, 1080);
        let res2 = Resolution::new(1920, 1080);
        assert_eq!(res1, res2);
    }

    #[test]
    fn inequality() {
        let res1 = Resolution::new(1920, 1080);
        let res2 = Resolution::new(1920, 1079);
        assert_ne!(res1, res2);
    }

    #[test]
    fn ordering_by_width_first() {
        let res1 = Resolution::new(1280, 1080);
        let res2 = Resolution::new(1920, 720);
        assert!(res1 < res2);
    }

    #[test]
    fn ordering_same_width_different_height() {
        let res1 = Resolution::new(1920, 1080);
        let res2 = Resolution::new(1920, 1440);
        assert!(res1 < res2);
    }

    #[test]
    fn ordering_vertical_vs_horizontal() {
        let vertical = Resolution::new(1080, 1920);
        let horizontal = Resolution::new(1920, 1080);
        assert!(vertical < horizontal);
    }
}

#[cfg(test)]
mod test_resolution_hash {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn same_resolutions_hash_equal() {
        let mut set = HashSet::new();
        set.insert(Resolution::new(1920, 1080));
        set.insert(Resolution::new(1920, 1080));
        assert_eq!(set.len(), 1);
    }

    #[test]
    fn different_resolutions_hash_different() {
        let mut set = HashSet::new();
        set.insert(Resolution::new(1920, 1080));
        set.insert(Resolution::new(1280, 720));
        assert_eq!(set.len(), 2);
    }
}

#[cfg(test)]
mod test_label_exact_matches {
    use super::*;

    #[test]
    fn exact_matches_horizontal() {
        assert_eq!(Resolution::new(1280, 720).label(), "720p");
        assert_eq!(Resolution::new(1920, 1080).label(), "1080p");
        assert_eq!(Resolution::new(2560, 1440).label(), "1440p");
        assert_eq!(Resolution::new(3840, 2160).label(), "2160p");
    }

    #[test]
    fn exact_matches_vertical() {
        assert_eq!(Resolution::new(720, 1280).label(), "Vertical.720p");
        assert_eq!(Resolution::new(1080, 1920).label(), "Vertical.1080p");
        assert_eq!(Resolution::new(1440, 2560).label(), "Vertical.1440p");
        assert_eq!(Resolution::new(2160, 3840).label(), "Vertical.2160p");
    }

    #[test]
    fn exact_matches_480p() {
        assert_eq!(Resolution::new(640, 480).label(), "480p");
        assert_eq!(Resolution::new(720, 480).label(), "480p");
    }

    #[test]
    fn exact_matches_540p() {
        assert_eq!(Resolution::new(720, 540).label(), "540p");
    }

    #[test]
    fn exact_matches_960x540() {
        assert_eq!(Resolution::new(960, 540).label(), "540p");
    }

    #[test]
    fn exact_matches_544p() {
        assert_eq!(Resolution::new(720, 544).label(), "544p");
    }

    #[test]
    fn exact_matches_576p() {
        assert_eq!(Resolution::new(720, 576).label(), "576p");
    }

    #[test]
    fn exact_matches_600p() {
        assert_eq!(Resolution::new(800, 600).label(), "600p");
    }

    #[test]
    fn exact_matches_vertical_480p() {
        assert_eq!(Resolution::new(480, 640).label(), "Vertical.480p");
        assert_eq!(Resolution::new(480, 720).label(), "Vertical.480p");
    }

    #[test]
    fn exact_matches_vertical_540p() {
        assert_eq!(Resolution::new(540, 720).label(), "Vertical.540p");
    }

    #[test]
    fn exact_matches_vertical_540x960() {
        assert_eq!(Resolution::new(540, 960).label(), "Vertical.540p");
    }

    #[test]
    fn exact_matches_vertical_544p() {
        assert_eq!(Resolution::new(544, 720).label(), "Vertical.544p");
    }

    #[test]
    fn exact_matches_vertical_576p() {
        assert_eq!(Resolution::new(576, 720).label(), "Vertical.576p");
    }

    #[test]
    fn exact_matches_vertical_600p() {
        assert_eq!(Resolution::new(600, 800).label(), "Vertical.600p");
    }

    #[test]
    fn sd_resolutions() {
        assert_eq!(Resolution::new(640, 480).label(), "480p");
        assert_eq!(Resolution::new(720, 576).label(), "576p");
    }
}

#[cfg(test)]
mod test_label_fuzzy_matches {
    use super::*;

    #[test]
    fn approximate_matches() {
        assert_eq!(Resolution::new(1920, 1078).label(), "1080p");
        assert_eq!(Resolution::new(1278, 716).label(), "720p");
        assert_eq!(Resolution::new(2540, 1442).label(), "1440p");
        assert_eq!(Resolution::new(1442, 2540).label(), "Vertical.1440p");
        assert_eq!(Resolution::new(3820, 2162).label(), "2160p");
        assert_eq!(Resolution::new(1260, 710).label(), "720p");
    }

    #[test]
    fn horizontal_near_boundaries() {
        // Just inside lower tolerance for 1080p
        assert_eq!(Resolution::new(1872, 1053).label(), "1080p");
        // Just inside upper tolerance for 1080p
        assert_eq!(Resolution::new(1968, 1107).label(), "1080p");
    }

    #[test]
    fn vertical_near_boundaries() {
        assert_eq!(Resolution::new(1078, 1918).label(), "Vertical.1080p");
    }

    #[test]
    fn fuzzy_matches_4k_variations() {
        assert_eq!(Resolution::new(3800, 2140).label(), "2160p");
        assert_eq!(Resolution::new(3860, 2170).label(), "2160p");
    }

    #[test]
    fn lower_bound_tolerance() {
        assert_eq!(Resolution::new(1267, 713).label(), "720p");
    }

    #[test]
    fn upper_bound_tolerance() {
        assert_eq!(Resolution::new(1292, 727).label(), "720p");
    }

    #[test]
    fn near_720p_within_tolerance() {
        assert_eq!(Resolution::new(1270, 715).label(), "720p");
    }

    #[test]
    fn slightly_cropped_1080p() {
        assert_eq!(Resolution::new(1920, 1072).label(), "1080p");
    }

    #[test]
    fn vertical_1080p_slightly_off() {
        assert_eq!(Resolution::new(1078, 1918).label(), "Vertical.1080p");
    }

    #[test]
    fn just_inside_tolerance_1080p() {
        assert_eq!(Resolution::new(1872, 1053).label(), "1080p");
    }

    #[test]
    fn just_outside_tolerance_1080p() {
        assert_eq!(Resolution::new(1800, 1000).label(), "1800x1000");
    }
}

#[cfg(test)]
mod test_label_out_of_range {
    use super::*;

    #[test]
    fn unknown_resolutions() {
        assert_eq!(Resolution::new(1024, 768).label(), "1024x768");
        assert_eq!(Resolution::new(3000, 2000).label(), "3000x2000");
    }

    #[test]
    fn beyond_tolerance() {
        assert_eq!(Resolution::new(1250, 790).label(), "1250x790");
    }

    #[test]
    fn near_720p_outside_tolerance() {
        assert_eq!(Resolution::new(1200, 680).label(), "1200x680");
    }

    #[test]
    fn small_resolutions() {
        assert_eq!(Resolution::new(320, 240).label(), "320x240");
        assert_eq!(Resolution::new(160, 120).label(), "160x120");
    }

    #[test]
    fn unusual_aspect_ratios() {
        assert_eq!(Resolution::new(2560, 1080).label(), "2560x1080");
        assert_eq!(Resolution::new(500, 2000).label(), "Vertical.500x2000");
    }

    #[test]
    fn between_known_resolutions() {
        assert_eq!(Resolution::new(1600, 900).label(), "1600x900");
    }

    #[test]
    fn unknown_horizontal() {
        assert_eq!(Resolution::new(1234, 567).label(), "1234x567");
    }

    #[test]
    fn unknown_vertical() {
        assert_eq!(Resolution::new(567, 1234).label(), "Vertical.567x1234");
    }

    #[test]
    fn square_treated_as_horizontal() {
        let resolution = Resolution::new(500, 500);
        assert_eq!(resolution.label(), "500x500");
        assert!(!resolution.label().contains("Vertical"));
    }

    #[test]
    fn resolution_8k_horizontal() {
        assert_eq!(Resolution::new(7680, 4320).label(), "7680x4320");
    }

    #[test]
    fn resolution_8k_vertical() {
        assert_eq!(Resolution::new(4320, 7680).label(), "Vertical.4320x7680");
    }

    #[test]
    fn ultrawide_1440p() {
        assert_eq!(Resolution::new(3440, 1440).label(), "3440x1440");
    }

    #[test]
    fn dci_4k() {
        assert_eq!(Resolution::new(4096, 2160).label(), "4096x2160");
    }

    #[test]
    fn exact_1440p() {
        assert_eq!(Resolution::new(2560, 1440).label(), "1440p");
    }

    #[test]
    fn exact_vertical_1440p() {
        assert_eq!(Resolution::new(1440, 2560).label(), "Vertical.1440p");
    }

    #[test]
    fn very_small_resolution() {
        assert_eq!(Resolution::new(64, 64).label(), "64x64");
    }

    #[test]
    fn single_pixel() {
        assert_eq!(Resolution::new(1, 1).label(), "1x1");
    }

    #[test]
    fn zero_dimensions() {
        assert_eq!(Resolution::new(0, 0).label(), "0x0");
    }
}

#[cfg(test)]
mod test_fuzzy_resolutions {
    use super::*;

    #[test]
    fn count_matches_known() {
        assert_eq!(FUZZY_RESOLUTIONS.len(), KNOWN_RESOLUTIONS.len());
    }

    #[test]
    fn fuzzy_resolution_1080p_bounds() {
        let res_1080p = FUZZY_RESOLUTIONS
            .iter()
            .find(|r| r.label_height == 1080)
            .expect("1080p should exist in fuzzy resolutions");

        assert!(res_1080p.width_range.0 < 1920);
        assert!(res_1080p.width_range.1 > 1920);
        assert!(res_1080p.height_range.0 < 1080);
        assert!(res_1080p.height_range.1 > 1080);
    }

    #[test]
    fn fuzzy_resolution_720p_bounds() {
        let res_720p = FUZZY_RESOLUTIONS
            .iter()
            .find(|r| r.label_height == 720)
            .expect("720p should exist in fuzzy resolutions");

        assert!(res_720p.width_range.0 < 1280);
        assert!(res_720p.width_range.1 > 1280);
        assert!(res_720p.height_range.0 < 720);
        assert!(res_720p.height_range.1 > 720);
    }

    #[test]
    fn resolution_match_display() {
        let res_match = ResolutionMatch {
            label_height: 1080,
            target_width: 1920,
            width_range: (1872, 1968),
            height_range: (1053, 1107),
        };
        let display = format!("{res_match}");
        assert!(display.contains("1080p"));
        assert!(display.contains("width"));
        assert!(display.contains("height"));
    }

    #[test]
    fn fuzzy_resolution_480p_bounds() {
        let res_480p = FUZZY_RESOLUTIONS
            .iter()
            .find(|r| r.label_height == 480)
            .expect("480p should exist in fuzzy resolutions");

        assert!(res_480p.height_range.0 < 480);
        assert!(res_480p.height_range.1 > 480);
    }

    #[test]
    fn fuzzy_resolution_2160p_bounds() {
        let res_2160p = FUZZY_RESOLUTIONS
            .iter()
            .find(|r| r.label_height == 2160)
            .expect("2160p should exist in fuzzy resolutions");

        assert!(res_2160p.width_range.0 < 3840);
        assert!(res_2160p.width_range.1 > 3840);
        assert!(res_2160p.height_range.0 < 2160);
        assert!(res_2160p.height_range.1 > 2160);
    }

    #[test]
    fn no_overlapping_height_ranges() {
        for (index, left) in FUZZY_RESOLUTIONS.iter().enumerate() {
            for right in &FUZZY_RESOLUTIONS[(index + 1)..] {
                if left.label_height == right.label_height {
                    continue;
                }
                let widths_overlap =
                    left.width_range.0 <= right.width_range.1 && left.width_range.1 >= right.width_range.0;
                let heights_overlap =
                    left.height_range.0 <= right.height_range.1 && left.height_range.1 >= right.height_range.0;
                if widths_overlap && heights_overlap {
                    // Only 540p and 544p share a 720-wide fuzzy overlap, and closest match resolves it.
                    let pair = (
                        left.label_height.min(right.label_height),
                        left.label_height.max(right.label_height),
                    );
                    assert_eq!(pair, (540, 544));
                }
            }
        }
        assert_eq!(Resolution::new(718, 544).label(), "544p");
        assert_eq!(Resolution::new(720, 546).label(), "544p");
        assert_eq!(Resolution::new(720, 541).label(), "540p");
        assert_eq!(Resolution::new(544, 718).label(), "Vertical.544p");
    }

    #[test]
    fn all_known_resolutions_have_fuzzy_match() {
        for (width, height) in KNOWN_RESOLUTIONS {
            let resolution = Resolution::new(*width, *height);
            let label = resolution.label();
            assert!(
                label.ends_with('p'),
                "Known resolution {width}x{height} should have a standard label, got {label}"
            );
        }
    }
}

#[cfg(test)]
mod test_compute_bounds {
    use super::*;

    #[test]
    fn standard_resolution() {
        let bounds = compute_bounds(1080);
        assert_eq!(bounds.0, 1053);
        assert_eq!(bounds.1, 1107);
    }

    #[test]
    fn zero() {
        let bounds = compute_bounds(0);
        assert_eq!(bounds, (0, 0));
    }

    #[test]
    fn small_value() {
        let bounds = compute_bounds(100);
        assert_eq!(bounds.0, 98);
        assert_eq!(bounds.1, 102);
    }

    #[test]
    fn bounds_720p() {
        let bounds = compute_bounds(720);
        assert_eq!(bounds.0, 702);
        assert_eq!(bounds.1, 738);
    }

    #[test]
    fn bounds_4k_height() {
        let bounds = compute_bounds(2160);
        assert_eq!(bounds.0, 2106);
        assert_eq!(bounds.1, 2214);
    }

    #[test]
    fn bounds_4k_width() {
        let bounds = compute_bounds(3840);
        assert_eq!(bounds.0, 3744);
        assert_eq!(bounds.1, 3936);
    }

    #[test]
    fn bounds_very_small_value() {
        let bounds = compute_bounds(10);
        assert_eq!(bounds.0, 10);
        assert_eq!(bounds.1, 10);
    }

    #[test]
    fn bounds_one() {
        let bounds = compute_bounds(1);
        assert_eq!(bounds.0, 1);
        assert_eq!(bounds.1, 1);
    }

    #[test]
    fn bounds_large_value() {
        let bounds = compute_bounds(7680);
        assert_eq!(bounds.0, 7488);
        assert_eq!(bounds.1, 7872);
    }
}

#[cfg(test)]
mod test_full_resolution_regex {
    use super::*;

    #[test]
    fn matches_3_digit_dimensions() {
        let regex = Resolution::full_resolution_regex();
        assert!(regex.is_match("video.640x480.mp4"));
        assert!(regex.is_match("video.720x540.mp4"));
        assert!(regex.is_match("video.800x600.mp4"));
    }

    #[test]
    fn matches_4_digit_dimensions() {
        let regex = Resolution::full_resolution_regex();
        assert!(regex.is_match("video.1920x1080.mp4"));
        assert!(regex.is_match("video.2560x1440.mp4"));
        assert!(regex.is_match("video.3840x2160.mp4"));
    }

    #[test]
    fn matches_mixed_digit_counts() {
        let regex = Resolution::full_resolution_regex();
        assert!(regex.is_match("video.1920x720.mp4"));
        assert!(regex.is_match("video.720x1280.mp4"));
    }

    #[test]
    fn matches_vertical_prefix() {
        let regex = Resolution::full_resolution_regex();
        assert!(regex.is_match("video.Vertical.1080x1920.mp4"));
        assert!(regex.is_match("video.vertical.720x1280.mp4"));
        assert!(regex.is_match("video.VERTICAL.1920x1080.mp4"));
    }

    #[test]
    fn does_not_match_p_labels() {
        let regex = Resolution::full_resolution_regex();
        assert!(!regex.is_match("video.480p.mp4"));
        assert!(!regex.is_match("video.720p.mp4"));
        assert!(!regex.is_match("video.1080p.mp4"));
        assert!(!regex.is_match("video.Vertical.1080p.mp4"));
    }

    #[test]
    fn does_not_match_too_few_digits() {
        let regex = Resolution::full_resolution_regex();
        assert!(!regex.is_match("video.12x34.mp4"));
        assert!(!regex.is_match("video.99x99.mp4"));
    }

    #[test]
    fn does_not_match_too_many_digits() {
        let regex = Resolution::full_resolution_regex();
        assert!(!regex.is_match("video.19200x10800.mp4"));
        assert!(!regex.is_match("video.12345x67890.mp4"));
    }

    #[test]
    fn does_not_match_wrong_separator() {
        let regex = Resolution::full_resolution_regex();
        assert!(!regex.is_match("video.1920-1080.mp4"));
        assert!(!regex.is_match("video.1920*1080.mp4"));
        assert!(!regex.is_match("video.1920_1080.mp4"));
    }

    #[test]
    fn matches_at_word_boundaries() {
        let regex = Resolution::full_resolution_regex();
        assert!(regex.is_match("prefix.1920x1080.suffix"));
        assert!(regex.is_match("1920x1080"));

        let text = "video.800.600.811x600.600.mp4";
        let mat = regex.find(text).expect("should match");
        assert_eq!(mat.as_str(), "811x600");
    }

    #[test]
    fn extracts_correct_match() {
        let regex = Resolution::full_resolution_regex();

        let text = "clip.1920x1080.final.mp4";
        let mat = regex.find(text).expect("should match");
        assert_eq!(mat.as_str(), "1920x1080");

        let text = "video.Vertical.1080x1920.mp4";
        let mat = regex.find(text).expect("should match");
        assert_eq!(mat.as_str(), "Vertical.1080x1920");
    }
}

#[cfg(test)]
mod test_p_label_regex {
    use super::*;

    #[test]
    fn matches_all_standard_labels() {
        let regex = Resolution::p_label_regex();
        assert!(regex.is_match("video.480p.mp4"));
        assert!(regex.is_match("video.540p.mp4"));
        assert!(regex.is_match("video.544p.mp4"));
        assert!(regex.is_match("video.576p.mp4"));
        assert!(regex.is_match("video.600p.mp4"));
        assert!(regex.is_match("video.720p.mp4"));
        assert!(regex.is_match("video.1080p.mp4"));
        assert!(regex.is_match("video.1440p.mp4"));
        assert!(regex.is_match("video.2160p.mp4"));
    }

    #[test]
    fn matches_case_insensitive() {
        let regex = Resolution::p_label_regex();
        assert!(regex.is_match("video.1080P.mp4"));
        assert!(regex.is_match("video.720P.mp4"));
    }

    #[test]
    fn matches_vertical_prefix() {
        let regex = Resolution::p_label_regex();
        assert!(regex.is_match("video.Vertical.720p.mp4"));
        assert!(regex.is_match("video.vertical.1080p.mp4"));
        assert!(regex.is_match("video.VERTICAL.2160p.mp4"));
    }

    #[test]
    fn does_not_match_full_dimensions() {
        let regex = Resolution::p_label_regex();
        assert!(!regex.is_match("video.1920x1080.mp4"));
        assert!(!regex.is_match("video.640x480.mp4"));
        assert!(!regex.is_match("video.Vertical.1080x1920.mp4"));
    }

    #[test]
    fn does_not_match_unknown_labels() {
        let regex = Resolution::p_label_regex();
        assert!(!regex.is_match("video.360p.mp4"));
        assert!(!regex.is_match("video.4320p.mp4"));
        assert!(!regex.is_match("video.900p.mp4"));
    }

    #[test]
    fn does_not_match_without_p_suffix() {
        let regex = Resolution::p_label_regex();
        assert!(!regex.is_match("video.1080.mp4"));
        assert!(!regex.is_match("video.720.mp4"));
    }

    #[test]
    fn matches_at_word_boundaries() {
        let regex = Resolution::p_label_regex();
        assert!(regex.is_match("my.video.1080p.x265.mp4"));
        assert!(regex.is_match("1080p"));

        // Should not match "720p" within "12720p"
        let text = "video.12720p.mp4";
        assert!(!regex.is_match(text));
    }

    #[test]
    fn extracts_correct_match() {
        let regex = Resolution::p_label_regex();

        let text = "my.video.1080p.x265.mp4";
        let mat = regex.find(text).expect("should match");
        assert_eq!(mat.as_str(), "1080p");

        let text = "video.Vertical.720p.mp4";
        let mat = regex.find(text).expect("should match");
        assert_eq!(mat.as_str(), "Vertical.720p");
    }

    #[test]
    fn matches_multiple_finds_first() {
        let regex = Resolution::p_label_regex();
        let text = "video.720p.or.1080p.mp4";
        let mat = regex.find(text).expect("should match");
        assert_eq!(mat.as_str(), "720p");
    }
}

#[cfg(test)]
mod test_dimension_regex {
    use super::*;

    #[test]
    fn known_resolution_returns_cached_regex() {
        let resolution = Resolution::new(1920, 1080);
        let regex = resolution.dimension_regex().expect("should succeed");

        // Verify it's borrowed (from cache)
        assert!(matches!(regex, std::borrow::Cow::Borrowed(_)));

        // Verify it matches correct patterns
        assert!(regex.is_match("video.1920x1080.mp4"));
        assert!(regex.is_match("video.1080x1920.mp4"));
        assert!(regex.is_match("video.Vertical.1080x1920.mp4"));
        assert!(regex.is_match("video.vertical1920x1080.mp4"));
    }

    #[test]
    fn known_resolution_does_not_match_other_resolutions() {
        let resolution = Resolution::new(1920, 1080);
        let regex = resolution.dimension_regex().expect("should succeed");

        // Should NOT match other resolutions
        assert!(!regex.is_match("video.2560x1440.mp4"));
        assert!(!regex.is_match("video.3840x2160.mp4"));
        assert!(!regex.is_match("video.1280x720.mp4"));
        assert!(!regex.is_match("video.720x540.mp4"));
    }

    #[test]
    fn unknown_resolution_creates_new_regex() {
        let resolution = Resolution::new(999, 888);
        let regex = resolution.dimension_regex().expect("should succeed");

        // Verify it's owned (not from cache)
        assert!(matches!(regex, std::borrow::Cow::Owned(_)));

        // Verify it matches correct patterns
        assert!(regex.is_match("video.999x888.mp4"));
        assert!(regex.is_match("video.888x999.mp4"));
        assert!(regex.is_match("video.Vertical.888x999.mp4"));
    }

    #[test]
    fn unknown_resolution_does_not_match_others() {
        let resolution = Resolution::new(999, 888);
        let regex = resolution.dimension_regex().expect("should succeed");

        // Should NOT match other resolutions
        assert!(!regex.is_match("video.1920x1080.mp4"));
        assert!(!regex.is_match("video.998x888.mp4"));
        assert!(!regex.is_match("video.999x887.mp4"));
    }

    #[test]
    fn all_known_resolutions_are_cached() {
        // Test that all KNOWN_RESOLUTIONS have cached regexes
        for &(width, height) in KNOWN_RESOLUTIONS {
            let resolution = Resolution::new(width, height);
            let regex = resolution.dimension_regex().expect("should succeed");
            assert!(
                matches!(regex, std::borrow::Cow::Borrowed(_)),
                "Resolution {width}x{height} should be cached"
            );
        }
    }

    #[test]
    fn square_resolution_matches_only_one_pattern() {
        let resolution = Resolution::new(1000, 1000);
        let regex = resolution.dimension_regex().expect("should succeed");

        assert!(regex.is_match("video.1000x1000.mp4"));
        // Square resolutions don't generate WxH|HxW alternatives
        assert!(!regex.is_match("video.1000x1001.mp4"));
    }

    #[test]
    fn matches_case_insensitive_vertical() {
        let resolution = Resolution::new(1920, 1080);
        let regex = resolution.dimension_regex().expect("should succeed");

        assert!(regex.is_match("video.VERTICAL.1080x1920.mp4"));
        assert!(regex.is_match("video.Vertical.1080x1920.mp4"));
        assert!(regex.is_match("video.vertical.1080x1920.mp4"));
    }

    #[test]
    fn vertical_prefix_without_dot_is_matched() {
        let resolution = Resolution::new(1920, 1080);
        let regex = resolution.dimension_regex().expect("should succeed");

        assert!(regex.is_match("video.vertical1920x1080.mp4"));
        assert!(regex.is_match("video.Vertical1080x1920.mp4"));
    }

    #[test]
    fn respects_word_boundaries() {
        let resolution = Resolution::new(1920, 1080);
        let regex = resolution.dimension_regex().expect("should succeed");

        // Should match at word boundaries
        assert!(regex.is_match("1920x1080"));
        assert!(regex.is_match("video.1920x1080.mp4"));

        // Should NOT match if embedded in larger numbers
        assert!(!regex.is_match("video.11920x1080.mp4"));
        assert!(!regex.is_match("video.1920x10800.mp4"));
    }

    #[test]
    fn does_not_match_partial_numbers() {
        let resolution = Resolution::new(720, 540);
        let regex = resolution.dimension_regex().expect("should succeed");

        assert!(regex.is_match("video.720x540.mp4"));
        assert!(!regex.is_match("video.7200x540.mp4"));
        assert!(!regex.is_match("video.720x5400.mp4"));
    }

    #[test]
    fn extracts_correct_match_from_filename() {
        let resolution = Resolution::new(1920, 1080);
        let regex = resolution.dimension_regex().expect("should succeed");

        let text = "my.video.1920x1080.x265.mp4";
        let mat = regex.find(text).expect("should match");
        assert_eq!(mat.as_str(), "1920x1080");

        let text2 = "my.video.Vertical.1080x1920.x265.mp4";
        let mat2 = regex.find(text2).expect("should match");
        assert_eq!(mat2.as_str(), "Vertical.1080x1920");
    }

    #[test]
    fn all_cached_resolutions_match_both_orientations() {
        for &(width, height) in KNOWN_RESOLUTIONS {
            if width == height {
                // Skip square resolutions
                continue;
            }

            let resolution = Resolution::new(width, height);
            let regex = resolution.dimension_regex().expect("should succeed");

            let wxh = format!("video.{width}x{height}.mp4");
            let hxw = format!("video.{height}x{width}.mp4");

            assert!(regex.is_match(&wxh), "Resolution {width}x{height} should match {wxh}");
            assert!(regex.is_match(&hxw), "Resolution {width}x{height} should match {hxw}");
        }
    }
}

#[cfg(test)]
mod test_remove_dimensions {
    use std::borrow::Cow;

    use super::*;

    #[test]
    fn removes_non_standard_resolution_in_both_orientations() {
        let resolution = Resolution::new(1920, 800);
        assert_eq!(resolution.remove_dimensions("clip.1920x800.mp4").unwrap(), "clip..mp4");
        assert_eq!(resolution.remove_dimensions("clip.800x1920.mp4").unwrap(), "clip..mp4");
        assert_eq!(resolution.remove_dimensions("clip.Vertical.800X1920").unwrap(), "clip.");
    }

    #[test]
    fn name_without_dimensions_is_borrowed_unchanged() {
        let resolution = Resolution::new(1920, 800);
        let cleaned = resolution.remove_dimensions("clip.1080p.x265").unwrap();
        assert!(matches!(cleaned, Cow::Borrowed("clip.1080p.x265")));
    }

    #[test]
    fn other_full_resolution_is_kept() {
        let resolution = Resolution::new(1920, 800);
        let cleaned = resolution.remove_dimensions("clip.2560x1440").unwrap();
        assert!(matches!(cleaned, Cow::Borrowed("clip.2560x1440")));
        let known = Resolution::new(1920, 1080);
        assert_eq!(
            known.remove_dimensions("clip.2560x1440.1080x1920").unwrap(),
            "clip.2560x1440."
        );
    }

    #[test]
    fn dimensions_outside_three_or_four_digits_are_removed() {
        let wide = Resolution::new(15360, 8640);
        assert_eq!(wide.remove_dimensions("clip.15360x8640.mp4").unwrap(), "clip..mp4");
        let tiny = Resolution::new(64, 48);
        assert_eq!(tiny.remove_dimensions("clip.48x64.mp4").unwrap(), "clip..mp4");
    }

    #[test]
    fn embedded_numbers_are_not_removed() {
        let resolution = Resolution::new(1920, 800);
        assert_eq!(
            resolution.remove_dimensions("clip.11920x800").unwrap(),
            "clip.11920x800"
        );
        assert_eq!(
            resolution.remove_dimensions("clip.1920x8000").unwrap(),
            "clip.1920x8000"
        );
    }
}

#[cfg(test)]
mod test_exact_label_borrowed_fast_path {
    use std::borrow::Cow;

    use super::*;

    #[test]
    fn exact_known_horizontal_and_vertical_labels_are_borrowed() {
        let cases = [
            (640, 480, "480p"),
            (720, 480, "480p"),
            (720, 540, "540p"),
            (960, 540, "540p"),
            (720, 544, "544p"),
            (720, 576, "576p"),
            (800, 600, "600p"),
            (1280, 720, "720p"),
            (1920, 1080, "1080p"),
            (2560, 1440, "1440p"),
            (3840, 2160, "2160p"),
            (480, 640, "Vertical.480p"),
            (480, 720, "Vertical.480p"),
            (540, 720, "Vertical.540p"),
            (540, 960, "Vertical.540p"),
            (544, 720, "Vertical.544p"),
            (576, 720, "Vertical.576p"),
            (600, 800, "Vertical.600p"),
            (720, 1280, "Vertical.720p"),
            (1080, 1920, "Vertical.1080p"),
            (1440, 2560, "Vertical.1440p"),
            (2160, 3840, "Vertical.2160p"),
        ];

        for (width, height, expected) in cases {
            let label = Resolution::new(width, height).label();
            assert!(
                matches!(label, Cow::Borrowed(value) if value == expected),
                "Expected borrowed label {expected:?} for {width}x{height}, got {label:?}"
            );
        }
    }

    #[test]
    fn square_resolution_uses_unprefixed_dimensions() {
        assert_eq!(Resolution::new(1080, 1080).label(), "1080x1080");
    }
}
