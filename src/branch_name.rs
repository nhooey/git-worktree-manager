//! Branch-name validation for `new`: enforces descriptive multi-word
//! kebab-case names unless `--allow-name` is passed.

use std::fmt;

/// Generic words that must not be followed by a numeric counter suffix.
const GENERIC_COUNTER_WORDS: &[&str] = &["tmp", "wip", "test", "try", "new", "draft", "temp"];

/// One reason a branch name was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BranchNameReason {
    /// Starts with a date prefix (`\d{4}-?\d{2}`).
    LeadingDatePrefix,
    /// Consists only of a ticket identifier (`[A-Z]+-\d+`).
    BareTicketId,
    /// Ends with a numeric counter (`-N` or `N`) after a generic word.
    GenericCounter { word: String },
    /// Ends with a numeric counter (`-N` or `N`) after an existing branch name.
    ExistingBranchCounter { existing: String },
    /// Contains one or more underscores (`_`).
    Underscore,
    /// Uses `camelCase` or `PascalCase`.
    CamelCase,
    /// Has fewer than two hyphen-separated words.
    TooFewWords,
}

impl fmt::Display for BranchNameReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LeadingDatePrefix => f.write_str("starts with a date prefix"),
            Self::BareTicketId => f.write_str("is a bare ticket ID without a topic description"),
            Self::GenericCounter { word } => {
                write!(f, "uses a trailing counter after generic word \"{word}\"")
            }
            Self::ExistingBranchCounter { existing } => write!(
                f,
                "appends a trailing counter to existing branch \"{existing}\""
            ),
            Self::Underscore => f.write_str("contains underscores instead of hyphens"),
            Self::CamelCase => f.write_str("uses camelCase instead of kebab-case"),
            Self::TooFewWords => f.write_str("has fewer than 2 hyphen-separated words"),
        }
    }
}

/// Validation failure returned by [`validate_branch_name`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchNameError {
    pub name: String,
    pub reasons: Vec<BranchNameReason>,
}

impl fmt::Display for BranchNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let joined = self
            .reasons
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        write!(
            f,
            "branch name \"{}\" rejected: {joined}. Use a descriptive multi-word kebab-case name \
             (e.g. rate-limit-cache-eviction), or pass --allow-name to override.",
            self.name
        )
    }
}

/// Validates a new branch name against the repository's naming rules and its
/// `existing` branch names.
pub fn validate_branch_name(name: &str, existing: &[&str]) -> Result<(), BranchNameError> {
    let mut reasons = Vec::new();

    if has_leading_date_prefix(name) {
        reasons.push(BranchNameReason::LeadingDatePrefix);
    }
    if is_bare_ticket_id(name) {
        reasons.push(BranchNameReason::BareTicketId);
    }
    if let Some(word) = trailing_generic_counter(name) {
        reasons.push(BranchNameReason::GenericCounter {
            word: word.to_owned(),
        });
    }
    if let Some(branch) = trailing_existing_counter(name, existing) {
        reasons.push(BranchNameReason::ExistingBranchCounter {
            existing: branch.to_owned(),
        });
    }
    if name.contains('_') {
        reasons.push(BranchNameReason::Underscore);
    }
    if has_camel_case(name) {
        reasons.push(BranchNameReason::CamelCase);
    }
    if word_count(name) < 2 {
        reasons.push(BranchNameReason::TooFewWords);
    }

    if reasons.is_empty() {
        Ok(())
    } else {
        Err(BranchNameError {
            name: name.to_owned(),
            reasons,
        })
    }
}

/// Matches `^\d{4}-?\d{2}`.
fn has_leading_date_prefix(name: &str) -> bool {
    let bytes = name.as_bytes();
    let Some(year) = bytes.get(0..4) else {
        return false;
    };
    if !year.iter().all(u8::is_ascii_digit) {
        return false;
    }
    let rest = match bytes.get(4) {
        Some(b'-') => &bytes[5..],
        Some(_) => &bytes[4..],
        None => return false,
    };
    rest.get(0..2)
        .is_some_and(|month| month.iter().all(u8::is_ascii_digit))
}

/// Matches `^[A-Z]+-\d+$`.
fn is_bare_ticket_id(name: &str) -> bool {
    let Some((prefix, number)) = name.split_once('-') else {
        return false;
    };
    !prefix.is_empty()
        && prefix.bytes().all(|b| b.is_ascii_uppercase())
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit())
}

/// Returns the stem before trailing ASCII digits, or `None` when `name` has no
/// trailing counter.
fn strip_trailing_digits(name: &str) -> Option<&str> {
    let stem = name.trim_end_matches(|c: char| c.is_ascii_digit());
    (stem.len() < name.len()).then_some(stem)
}

/// Returns the generic word before a trailing `-N` or `N` counter, if any.
fn trailing_generic_counter(name: &str) -> Option<&str> {
    let stem = strip_trailing_digits(name)?;
    let base = stem.strip_suffix('-').unwrap_or(stem);
    let last_word = base.rsplit(['-', '/']).next().unwrap_or("");
    GENERIC_COUNTER_WORDS
        .iter()
        .any(|word| last_word.eq_ignore_ascii_case(word))
        .then_some(last_word)
}

/// Returns the matching branch in `existing` when `name` is `<existing>-N` or
/// `<existing>N`.
fn trailing_existing_counter<'a>(name: &str, existing: &[&'a str]) -> Option<&'a str> {
    let stem = strip_trailing_digits(name)?;
    let hyphen_base = stem.strip_suffix('-');
    existing
        .iter()
        .copied()
        .find(|branch| !branch.is_empty() && (*branch == stem || hyphen_base == Some(*branch)))
}

/// Detects `camelCase` (`aB`) and acronym-prefixed `PascalCase` (`ABc`).
fn has_camel_case(name: &str) -> bool {
    let bytes = name.as_bytes();
    let lower_to_upper = bytes
        .windows(2)
        .any(|pair| pair[0].is_ascii_lowercase() && pair[1].is_ascii_uppercase());
    let acronym_to_lower = bytes.windows(3).any(|triple| {
        triple[0].is_ascii_uppercase()
            && triple[1].is_ascii_uppercase()
            && triple[2].is_ascii_lowercase()
    });
    lower_to_upper || acronym_to_lower
}

/// Counts non-empty hyphen-separated words in `name`.
fn word_count(name: &str) -> usize {
    name.split('-').filter(|part| !part.is_empty()).count()
}

#[cfg(test)]
mod tests;
