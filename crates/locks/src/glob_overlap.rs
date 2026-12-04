//! Path glob normalization, compilation via `globset`, and overlap detection.

use std::collections::HashMap;

use globset::{GlobBuilder, GlobMatcher, GlobSet, GlobSetBuilder};

use crate::LockError;

/// A normalized, validated path glob compiled with [`globset`].
#[derive(Debug, Clone)]
pub(crate) struct CompiledGlob {
    pattern: String,
    matcher: GlobMatcher,
    has_wildcards: bool,
}

impl CompiledGlob {
    /// Normalize and compile `raw` into a [`CompiledGlob`].
    pub(crate) fn parse(raw: &str) -> Result<Self, LockError> {
        let pattern = normalize_pattern(raw)?;
        let glob = GlobBuilder::new(&pattern)
            .literal_separator(true)
            .build()
            .map_err(|err| LockError::InvalidGlob {
                pattern: raw.to_owned(),
                reason: err.to_string(),
            })?;
        let has_wildcards = contains_glob_meta(&pattern);
        Ok(Self {
            pattern,
            matcher: glob.compile_matcher(),
            has_wildcards,
        })
    }

    /// The normalized glob pattern (forward slashes, no leading `./` or trailing `/`).
    pub(crate) fn pattern(&self) -> &str {
        &self.pattern
    }

    /// Returns `true` if `self` and `other` can match at least one common path.
    pub(crate) fn overlaps(&self, other: &Self) -> bool {
        if self.pattern == other.pattern {
            return true;
        }
        if self.matcher.is_match(&other.pattern) || other.matcher.is_match(&self.pattern) {
            return true;
        }
        if !self.has_wildcards && !other.has_wildcards {
            return false;
        }
        if !self.has_wildcards || !other.has_wildcards {
            if has_slash_in_braces(&self.pattern) || has_slash_in_braces(&other.pattern) {
                return false;
            }
            // One side is a literal path and the other is a glob: `globset` checked exact match
            // above, except for the case where a trailing `/**` meets its own directory prefix
            // (e.g. `src/**` vs `src`). Segment overlap catches that cleanly.
            return segments_overlap_patterns(&self.pattern, &other.pattern);
        }
        // Both sides contain wildcards. If either has a slash inside `{...}` brace alternation,
        // splitting on `/` would break the brace expression; be conservative so we never miss a
        // real overlap.
        if has_slash_in_braces(&self.pattern) || has_slash_in_braces(&other.pattern) {
            return true;
        }
        segments_overlap_patterns(&self.pattern, &other.pattern)
    }
}

/// Build a [`GlobSet`] from a slice of already-validated [`CompiledGlob`]s.
pub(crate) fn build_glob_set(globs: &[CompiledGlob]) -> Result<GlobSet, LockError> {
    let mut builder = GlobSetBuilder::new();
    for item in globs {
        let glob = GlobBuilder::new(item.pattern())
            .literal_separator(true)
            .build()
            .map_err(|err| LockError::InvalidGlob {
                pattern: item.pattern().to_owned(),
                reason: err.to_string(),
            })?;
        builder.add(glob);
    }
    builder.build().map_err(|err| LockError::InvalidGlob {
        pattern: String::new(),
        reason: err.to_string(),
    })
}

/// Normalize a repo-relative path or glob pattern for consistent cross-platform matching.
pub(crate) fn normalize_pattern(raw: &str) -> Result<String, LockError> {
    if raw.trim().is_empty() {
        return Err(LockError::InvalidGlob {
            pattern: raw.to_owned(),
            reason: "pattern must not be empty".to_owned(),
        });
    }
    let replaced = raw.replace('\\', "/");
    let mut segments = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(LockError::InvalidGlob {
                pattern: raw.to_owned(),
                reason: "pattern must not contain '..' segments".to_owned(),
            });
        }
        segments.push(seg);
    }
    if segments.is_empty() {
        return Err(LockError::InvalidGlob {
            pattern: raw.to_owned(),
            reason: "pattern must not be empty".to_owned(),
        });
    }
    Ok(segments.join("/"))
}

fn contains_glob_meta(s: &str) -> bool {
    s.bytes()
        .any(|b| matches!(b, b'*' | b'?' | b'[' | b']' | b'{' | b'}'))
}

fn has_slash_in_braces(pattern: &str) -> bool {
    let mut depth: usize = 0;
    for ch in pattern.chars() {
        match ch {
            '{' => depth = depth.saturating_add(1),
            '}' => depth = depth.saturating_sub(1),
            '/' if depth > 0 => return true,
            _ => {}
        }
    }
    false
}

fn segments_overlap_patterns(a: &str, b: &str) -> bool {
    let a_segs: Vec<&str> = a.split('/').collect();
    let b_segs: Vec<&str> = b.split('/').collect();
    let mut memo = HashMap::new();
    segments_overlap(&a_segs, &b_segs, &mut memo)
}

fn segments_overlap(a: &[&str], b: &[&str], memo: &mut HashMap<(usize, usize), bool>) -> bool {
    let key = (a.len(), b.len());
    if let Some(&cached) = memo.get(&key) {
        return cached;
    }
    let result = match (a, b) {
        ([], []) => true,
        ([], rest) | (rest, []) => rest.iter().all(|seg| *seg == "**"),
        (["**", a_rest @ ..], [_, b_rest @ ..]) => {
            segments_overlap(a_rest, b, memo) || segments_overlap(a, b_rest, memo)
        }
        ([_, a_rest @ ..], ["**", b_rest @ ..]) => {
            segments_overlap(a, b_rest, memo) || segments_overlap(a_rest, b, memo)
        }
        ([a_head, a_rest @ ..], [b_head, b_rest @ ..]) => {
            single_segment_overlap(a_head, b_head) && segments_overlap(a_rest, b_rest, memo)
        }
    };
    memo.insert(key, result);
    result
}

fn single_segment_overlap(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let a_meta = contains_glob_meta(a);
    let b_meta = contains_glob_meta(b);
    if !a_meta && !b_meta {
        return false;
    }
    if a_meta && !b_meta {
        return segment_glob_matches(a, b);
    }
    if !a_meta && b_meta {
        return segment_glob_matches(b, a);
    }
    // Both segments have glob metacharacters. If either uses character classes or brace
    // alternation, stay conservative to guarantee no missed overlaps.
    if a.contains('[') || a.contains('{') || b.contains('[') || b.contains('{') {
        return true;
    }
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let mut memo = HashMap::new();
    chars_overlap(&a_chars, &b_chars, &mut memo)
}

fn segment_glob_matches(pattern: &str, literal: &str) -> bool {
    match GlobBuilder::new(pattern).literal_separator(true).build() {
        Ok(glob) => glob.compile_matcher().is_match(literal),
        Err(_) => true,
    }
}

fn chars_overlap(a: &[char], b: &[char], memo: &mut HashMap<(usize, usize), bool>) -> bool {
    let key = (a.len(), b.len());
    if let Some(&cached) = memo.get(&key) {
        return cached;
    }
    let result = match (a, b) {
        ([], []) => true,
        ([], rest) | (rest, []) => rest.iter().all(|ch| *ch == '*'),
        (['*', a_rest @ ..], [_, b_rest @ ..]) => {
            chars_overlap(a_rest, b, memo) || chars_overlap(a, b_rest, memo)
        }
        ([_, a_rest @ ..], ['*', b_rest @ ..]) => {
            chars_overlap(a, b_rest, memo) || chars_overlap(a_rest, b, memo)
        }
        ([a_head, a_rest @ ..], [b_head, b_rest @ ..]) => {
            (*a_head == '?' || *b_head == '?' || a_head == b_head)
                && chars_overlap(a_rest, b_rest, memo)
        }
    };
    memo.insert(key, result);
    result
}
