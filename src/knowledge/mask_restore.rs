use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;

use super::masking::{
    MASK_BYTE, MaskSpan, apply_masks, compute_detected_masks, compute_restore_masks, key_before,
};

const LOOSE_RUN_MIN_BYTES: usize = 4;
const LCS_MAX_CELLS: usize = 4_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaskedRunRefusal {
    pub new_line: u32,
    pub column: u32,
    pub mask_line: u32,
    pub key_name: Option<String>,
    pub shape: String,
    pub copied: bool,
    pub twin_line: Option<u32>,
    pub rival_line: Option<u32>,
    pub literal_hint: bool,
    pub undetected: bool,
}

pub fn holds_mask_run(bytes: &[u8]) -> bool {
    bytes
        .windows(LOOSE_RUN_MIN_BYTES)
        .any(|window| window.iter().all(|byte| *byte == MASK_BYTE))
}

impl MaskedRunRefusal {
    pub fn render(&self, relative_path: &str) -> String {
        let key = self
            .key_name
            .as_deref()
            .map_or(String::new(), |key| format!(" {key}"));
        if self.undetected {
            return format!(
                "{relative_path}:{}:{}: this edit keeps the masked secret value{key} from line {} \
                 ({}), but the new line no longer names it as a credential, so after the write \
                 SymForge would no longer recognize it and would show it in plain text. Keep a \
                 credential key name on that line (one with KEY, TOKEN, SECRET or PASSWORD in \
                 it), or replace the whole run of '*' with new text, for example an environment \
                 variable lookup. Nothing was written.",
                self.new_line, self.column, self.mask_line, self.shape
            );
        }
        if let Some(rival) = self.rival_line {
            return format!(
                "{relative_path}:{}:{}: the masked secret value{key} ({}) here can be the one \
                 from line {} or the one from line {}. They hold different values of the same \
                 length, and the edit does not show which one belongs here. Change or move only \
                 one of these two lines and the text around it per edit. Nothing was written.",
                self.new_line,
                self.column,
                self.shape,
                self.mask_line.min(rival),
                self.mask_line.max(rival)
            );
        }
        if let Some(twin) = self.twin_line {
            return format!(
                "{relative_path}:{}:{}: lines {} and {} show the same masked text{key} ({}) but \
                 hold different values, and the new text keeps only one of them, so the value \
                 to keep cannot be told apart. Change other text on the line you keep first, so \
                 the two lines differ, then remove the other line. Nothing was written.",
                self.new_line,
                self.column,
                self.mask_line.min(twin),
                self.mask_line.max(twin),
                self.shape
            );
        }
        let what = if self.copied {
            "copies the masked secret value"
        } else if self.literal_hint {
            "holds a run of '*' that may be part of the masked secret value"
        } else {
            "keeps only part of the masked secret value, or moves it off its line,"
        };
        let literal = if self.literal_hint {
            " If this run of '*' is literal text you mean to write, write it as fewer than four \
             '*' or with another character."
        } else {
            ""
        };
        format!(
            "{relative_path}:{}:{}: the new text {what}{key} from line {} ({}). A run of '*' that \
             masks a secret is written back as the real value when its line is the only line \
             with such a run that the edit changes, every run on it stays whole, and the edit \
             adds to the line without removing a word. Keep that run whole on its line, or \
             replace the whole run with new text, for example an environment variable \
             lookup.{literal} Nothing was written.",
            self.new_line, self.column, self.mask_line, self.shape
        )
    }
}

fn covered(spans: &[MaskSpan], range: &Range<usize>) -> bool {
    spans
        .iter()
        .any(|mask| mask.start <= range.start && range.end <= mask.end)
}

fn starts_of<'a>(haystack: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    haystack
        .windows(needle.len())
        .enumerate()
        .filter(move |(_, window)| *window == needle)
        .map(|(at, _)| at)
}

pub fn undetected_restore(
    root: Option<&Path>,
    relative_path: &str,
    current: &[u8],
    masks: &[MaskSpan],
    given: &[u8],
    restored: &[u8],
) -> Option<MaskedRunRefusal> {
    let before = compute_detected_masks(root, relative_path, current);
    let after = compute_detected_masks(root, relative_path, restored);
    for mask in masks {
        let range = mask.start.min(current.len())..mask.end.min(current.len());
        if range.is_empty() || !covered(&before, &range) {
            continue;
        }
        let value = &current[range];
        let written = starts_of(given, value).count();
        let mut exposed =
            starts_of(restored, value).filter(|at| !covered(&after, &(*at..*at + value.len())));
        let Some(first) = exposed.nth(written) else {
            continue;
        };
        let line_start = restored[..first]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |at| at + 1);
        let line = restored[..first]
            .iter()
            .filter(|byte| **byte == b'\n')
            .count();
        return Some(MaskedRunRefusal {
            new_line: u32::try_from(line + 1).unwrap_or(u32::MAX),
            column: u32::try_from(first - line_start + 1).unwrap_or(u32::MAX),
            mask_line: mask.line,
            key_name: mask.key_name.clone(),
            shape: mask.shape.clone(),
            copied: false,
            twin_line: None,
            rival_line: None,
            literal_hint: false,
            undetected: true,
        });
    }
    None
}

pub fn masked_image_eq(
    root: Option<&Path>,
    relative_path: &str,
    real: &[u8],
    candidate: &[u8],
) -> bool {
    if real.len() != candidate.len() {
        return false;
    }
    let mut masked = vec![false; real.len()];
    for mask in compute_restore_masks(root, relative_path, real) {
        for flag in &mut masked[mask.start.min(real.len())..mask.end.min(real.len())] {
            *flag = true;
        }
    }
    real.iter()
        .zip(candidate)
        .zip(&masked)
        .all(|((real, candidate), masked)| {
            real == candidate || (*masked && *candidate == MASK_BYTE)
        })
}

struct Segment {
    mask: usize,
    line: usize,
    cols: Range<usize>,
}

fn line_ranges(bytes: &[u8]) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    let mut start = 0;
    loop {
        let end = bytes[start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |at| start + at);
        let content_end = if end > start && bytes[end - 1] == b'\r' {
            end - 1
        } else {
            end
        };
        lines.push(start..content_end);
        if end == bytes.len() {
            return lines;
        }
        start = end + 1;
    }
}

fn segments(masks: &[MaskSpan], lines: &[Range<usize>]) -> Vec<Segment> {
    let mut out = Vec::new();
    for (index, mask) in masks.iter().enumerate() {
        let first = lines.partition_point(|line| line.end < mask.start);
        for (line_index, line) in lines.iter().enumerate().skip(first) {
            if line.start >= mask.end {
                break;
            }
            let start = mask.start.max(line.start);
            let end = mask.end.min(line.end);
            if start < end {
                out.push(Segment {
                    mask: index,
                    line: line_index,
                    cols: start - line.start..end - line.start,
                });
            }
        }
    }
    out.sort_unstable_by_key(|segment| (segment.line, segment.cols.start));
    out
}

enum Op {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

fn diff_lines(old: &[&[u8]], new: &[&[u8]]) -> Vec<Op> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (old_mid, new_mid) = (
        &old[prefix..old.len() - suffix],
        &new[prefix..new.len() - suffix],
    );
    let mut ops: Vec<Op> = (0..prefix).map(|at| Op::Equal(at, at)).collect();
    let (rows, cols) = (old_mid.len(), new_mid.len());
    if rows.saturating_mul(cols) <= LCS_MAX_CELLS {
        let width = cols + 1;
        let mut table = vec![0_u32; (rows + 1) * width];
        for i in (0..rows).rev() {
            for j in (0..cols).rev() {
                table[i * width + j] = if old_mid[i] == new_mid[j] {
                    table[(i + 1) * width + j + 1] + 1
                } else {
                    table[(i + 1) * width + j].max(table[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < rows || j < cols {
            if i < rows && j < cols && old_mid[i] == new_mid[j] {
                ops.push(Op::Equal(prefix + i, prefix + j));
                i += 1;
                j += 1;
            } else if j < cols
                && (i == rows || table[i * width + j + 1] >= table[(i + 1) * width + j])
            {
                ops.push(Op::Insert(prefix + j));
                j += 1;
            } else {
                ops.push(Op::Delete(prefix + i));
                i += 1;
            }
        }
    } else {
        ops.extend((0..rows).map(|i| Op::Delete(prefix + i)));
        ops.extend((0..cols).map(|j| Op::Insert(prefix + j)));
    }
    ops.extend((0..suffix).map(|at| Op::Equal(old.len() - suffix + at, new.len() - suffix + at)));
    ops
}

fn star_runs(line: &[u8], skip: &[Range<usize>]) -> Vec<Range<usize>> {
    let is_star =
        |at: usize| line[at] == MASK_BYTE && !skip.iter().any(|range| range.contains(&at));
    let mut runs = Vec::new();
    let mut at = 0;
    while at < line.len() {
        if !is_star(at) {
            at += 1;
            continue;
        }
        let start = at;
        while at < line.len() && is_star(at) {
            at += 1;
        }
        runs.push(start..at);
    }
    runs
}

fn common_ends(old: &[u8], new: &[u8]) -> (usize, usize) {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let room = old.len().min(new.len()) - prefix;
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take(room)
        .take_while(|(a, b)| a == b)
        .count();
    (prefix, suffix)
}

fn anchored(old: &[u8], new: &[u8], cols: &Range<usize>) -> Option<Range<usize>> {
    let (prefix, suffix) = common_ends(old, new);
    if cols.end <= prefix {
        return Some(cols.clone());
    }
    if cols.start >= old.len() - suffix {
        let shift = new.len() as isize - old.len() as isize;
        let start = cols.start.checked_add_signed(shift)?;
        return Some(start..start + cols.len());
    }
    None
}

fn paired_targets(old: &[u8], new: &[u8], on_line: &[&Segment]) -> Vec<Option<Range<usize>>> {
    if on_line.len() > 1 {
        if new.starts_with(old) || new.ends_with(old) {
            let shift = if new.starts_with(old) {
                0
            } else {
                new.len() - old.len()
            };
            return on_line
                .iter()
                .map(|segment| Some(segment.cols.start + shift..segment.cols.end + shift))
                .collect();
        }
        let old_runs = star_runs(old, &[]);
        let new_runs = star_runs(new, &[]);
        let old_keys = unique_anchors(
            old_runs
                .iter()
                .map(|run| (run.start, key_before(old, run.start).map(|key| &old[key]))),
        );
        let new_keys = unique_anchors(
            new_runs
                .iter()
                .enumerate()
                .map(|(at, run)| (at, key_before(new, run.start).map(|key| &new[key]))),
        );
        return on_line
            .iter()
            .map(|segment| {
                let key = &old[key_before(old, segment.cols.start)?];
                if old_keys.get(key).copied().flatten()? != segment.cols.start {
                    return None;
                }
                let run = &new_runs[new_keys.get(key).copied().flatten()?];
                (run.len() == segment.cols.len()).then(|| run.clone())
            })
            .collect();
    }
    let old_runs = star_runs(old, &[]);
    let new_runs = star_runs(new, &[]);
    let same_shape = old_runs.len() == on_line.len()
        && old_runs
            .iter()
            .zip(on_line)
            .all(|(run, segment)| *run == segment.cols)
        && new_runs.len() == old_runs.len()
        && new_runs
            .iter()
            .zip(&old_runs)
            .all(|(new, old)| new.len() == old.len());
    if same_shape {
        return new_runs.into_iter().map(Some).collect();
    }
    on_line
        .iter()
        .map(|segment| anchored(old, new, &segment.cols))
        .collect()
}

fn words(line: &[u8]) -> impl Iterator<Item = &[u8]> {
    line.split(|byte| byte.is_ascii() && !byte.is_ascii_alphanumeric() && *byte != b'_')
        .filter(|word| !word.is_empty())
}

fn holds_words_in_order(line: &[u8], part: &[u8]) -> bool {
    let mut line = words(line);
    words(part).all(|word| line.any(|other| other == word))
}

/// Where a line of the old text stands in the new one: at `first..=last` when
/// more than one new line may be it.
#[derive(Clone, Copy)]
struct Place {
    old: usize,
    first: usize,
    last: usize,
}

/// Whether another line changed sides with the line that went from `old` to
/// `new`.
fn crossed(places: &[Place], old: usize, new: usize) -> bool {
    places.iter().any(|place| {
        (place.old < old && place.first > new) || (place.old > old && place.last < new)
    })
}

/// The last line above `old` that another line above it was moved past, so
/// that a different line may now head the value at `new`.
fn displaced_header(places: &[Place], old: usize, new: usize) -> Option<usize> {
    let mut lowest = None;
    let mut found = None;
    for place in places
        .iter()
        .filter(|place| place.old < old && place.last < new)
    {
        if lowest.is_some_and(|lowest| lowest > place.last) {
            found = Some(place.old);
        }
        lowest = lowest.max(Some(place.first));
    }
    found
}

/// The key of a value, or the declared name in `name: Type = value`.
fn named_key(line: &[u8], start: usize) -> Option<&[u8]> {
    let key = key_before(line, start)?;
    let scope = line[..key.start]
        .iter()
        .rposition(|byte| matches!(byte, b';' | b'{' | b'('))
        .map_or(0, |at| at + 1);
    let colon = (scope..key.start).rev().find(|&at| {
        line[at] == b':' && line.get(at + 1) != Some(&b':') && (at == 0 || line[at - 1] != b':')
    });
    match colon {
        Some(at) if line[key.end..start].contains(&b'=') => key_before(line, at + 1),
        _ => Some(key),
    }
    .map(|key| &line[key])
}

fn line_anchor(prefix: &[u8]) -> Option<&[u8]> {
    let prefix = prefix.trim_ascii();
    prefix
        .iter()
        .any(u8::is_ascii_alphanumeric)
        .then_some(prefix)
}

fn value_separator(prefix: &[u8]) -> Option<u8> {
    prefix
        .iter()
        .rev()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace() && !super::masking::is_quote(*byte))
        .filter(|byte| matches!(byte, b'=' | b':' | b'(' | b',' | b'['))
}

fn unique_anchors<'a>(
    lines: impl Iterator<Item = (usize, Option<&'a [u8]>)>,
) -> HashMap<&'a [u8], Option<usize>> {
    let mut anchors = HashMap::new();
    for (line, anchor) in lines {
        if let Some(anchor) = anchor {
            anchors
                .entry(anchor)
                .and_modify(|previous| *previous = None)
                .or_insert(Some(line));
        }
    }
    anchors
}

struct Restorer<'a> {
    current: &'a [u8],
    masks: &'a [MaskSpan],
    old_lines: Vec<Range<usize>>,
    new_lines: Vec<Range<usize>>,
    served: Vec<u8>,
    segments: Vec<Segment>,
    restored: Vec<Option<(usize, usize)>>,
    out: Vec<u8>,
    filled: HashMap<usize, Vec<Range<usize>>>,
}

impl Restorer<'_> {
    fn old_line(&self, index: usize) -> &[u8] {
        &self.served[self.old_lines[index].clone()]
    }

    fn new_line(&self, index: usize) -> &[u8] {
        &self.out[self.new_lines[index].clone()]
    }

    fn on_line(&self, line: usize) -> impl Iterator<Item = usize> + '_ {
        let start = self.segments.partition_point(|segment| segment.line < line);
        (start..self.segments.len())
            .take_while(move |at| self.segments[*at].line == line)
            .filter(move |at| self.restored[*at].is_none())
    }

    fn fill(&mut self, segment: usize, new_line: usize, cols: Range<usize>) {
        let line = self.new_lines[new_line].clone();
        let source = &self.segments[segment];
        if cols.end > line.len()
            || cols.len() != source.cols.len()
            || self.out[line.start + cols.start..line.start + cols.end]
                .iter()
                .any(|byte| *byte != MASK_BYTE)
        {
            return;
        }
        let real_start = self.old_lines[source.line].start + source.cols.start;
        let real = &self.current[real_start..real_start + cols.len()];
        self.out[line.start + cols.start..line.start + cols.end].copy_from_slice(real);
        self.restored[segment] = Some((new_line, cols.start));
        self.filled.entry(new_line).or_default().push(cols);
    }

    fn restore_equal(&mut self, old: usize, new: usize) {
        let segments: Vec<_> = self.on_line(old).collect();
        for segment in segments {
            let cols = self.segments[segment].cols.clone();
            self.fill(segment, new, cols);
        }
    }

    fn restore_paired(
        &mut self,
        old: usize,
        new: usize,
        open: &[bool],
        pairs: &[(usize, usize)],
        places: &[Place],
    ) -> Result<(), MaskedRunRefusal> {
        let on_line: Vec<_> = self.on_line(old).collect();
        let refs: Vec<&Segment> = on_line.iter().map(|at| &self.segments[*at]).collect();
        let targets = paired_targets(self.old_line(old), self.new_line(new), &refs);
        let found: Vec<(usize, Range<usize>)> = on_line
            .into_iter()
            .zip(targets)
            .filter_map(|(segment, target)| Some((segment, target?)))
            .collect();
        for (segment, cols) in &found {
            if let Some(rival) = self.rival_line(*segment, new, cols.start, open, pairs, places) {
                return Err(self.rival_refusal(new, cols.start, &self.segments[*segment], rival));
            }
        }
        for (segment, cols) in found {
            self.fill(segment, new, cols);
        }
        Ok(())
    }

    fn real_value(&self, segment: &Segment) -> &[u8] {
        &self.real_line(segment.line)[segment.cols.clone()]
    }

    fn rival_refusal(
        &self,
        new: usize,
        start: usize,
        own: &Segment,
        rival: usize,
    ) -> MaskedRunRefusal {
        let mut refusal = self.refusal(new, &(start..start), own, false);
        refusal.rival_line = Some(u32::try_from(rival + 1).unwrap_or(u32::MAX));
        refusal
    }

    /// Every old line that names something, with its place in the new text: the
    /// unchanged line, or else the inserted lines with the same text, or else
    /// those with the same words and the longest common start. When too much is
    /// left to compare, only the outermost lines count, as if they had moved.
    fn places(&self, ops: &[Op]) -> Vec<Place> {
        let mut places = Vec::new();
        let mut deleted = Vec::new();
        let mut inserted = Vec::new();
        for op in ops {
            match *op {
                Op::Equal(old, new) if words(self.old_line(old)).next().is_some() => {
                    places.push(Place {
                        old,
                        first: new,
                        last: new,
                    });
                }
                Op::Delete(old) if words(self.old_line(old)).next().is_some() => deleted.push(old),
                Op::Insert(new) if words(self.new_line(new)).next().is_some() => inserted.push(new),
                _ => {}
            }
        }
        let mut by_text: HashMap<&[u8], (usize, usize)> = HashMap::new();
        for new in &inserted {
            by_text
                .entry(self.new_line(*new).trim_ascii())
                .and_modify(|(_, last)| *last = *new)
                .or_insert((*new, *new));
        }
        deleted.retain(|old| {
            let same = by_text.get(self.old_line(*old).trim_ascii());
            places.extend(same.map(|&(first, last)| Place {
                old: *old,
                first,
                last,
            }));
            same.is_none()
        });
        if deleted.len().saturating_mul(inserted.len()) > LCS_MAX_CELLS {
            for (old, new) in [
                (deleted[0], inserted[inserted.len() - 1]),
                (deleted[deleted.len() - 1], inserted[0]),
            ] {
                places.push(Place {
                    old,
                    first: new,
                    last: new,
                });
            }
        } else {
            places.extend(deleted.iter().filter_map(|&old| {
                let text = self.old_line(old);
                let shared = |new: usize| {
                    words(text)
                        .zip(words(self.new_line(new)))
                        .take_while(|(a, b)| a == b)
                        .count()
                };
                let fits: Vec<(usize, usize)> = inserted
                    .iter()
                    .filter(|new| {
                        let other = self.new_line(**new);
                        holds_words_in_order(other, text) || holds_words_in_order(text, other)
                    })
                    .map(|new| (shared(*new), *new))
                    .collect();
                let best = fits.iter().map(|(shared, _)| *shared).max()?;
                let mut news = fits
                    .into_iter()
                    .filter(|(shared, _)| *shared == best)
                    .map(|(_, new)| new);
                let first = news.next()?;
                Some(Place {
                    old,
                    first,
                    last: news.next_back().unwrap_or(first),
                })
            }));
        }
        places.sort_unstable_by_key(|place| place.old);
        places
    }

    /// The one rule for every restored value, however its line was found: when
    /// another line with the same words holds a different value of the same
    /// length, no line may have moved between the value and what names it.
    fn swapped_section(&self, places: &[Place]) -> Option<MaskedRunRefusal> {
        self.segments
            .iter()
            .zip(&self.restored)
            .find_map(|(own, restored)| {
                let (new, start) = (*restored)?;
                let header = displaced_header(places, own.line, new);
                let crossed = crossed(places, own.line, new);
                if header.is_none() && !crossed {
                    return None;
                }
                let twin = self.segments.iter().find(|twin| {
                    twin.line != own.line
                        && twin.mask != own.mask
                        && twin.cols.len() == own.cols.len()
                        && (crossed || header.is_some_and(|header| twin.line < header))
                        && self.real_value(twin) != self.real_value(own)
                        && words(self.old_line(twin.line)).eq(words(self.old_line(own.line)))
                })?;
                Some(self.rival_refusal(new, start, own, twin.line))
            })
    }

    /// The other line with a different value of the same length that could be
    /// the source of the run at `start` of `new`. Against a line that is also
    /// changed or removed (`open`) the text around the run has to prove the
    /// source; an unchanged line counts only when the new line names it instead.
    fn rival_line(
        &self,
        segment: usize,
        new: usize,
        start: usize,
        open: &[bool],
        pairs: &[(usize, usize)],
        places: &[Place],
    ) -> Option<usize> {
        let own = &self.segments[segment];
        let (old_line, new_line) = (self.old_line(own.line), self.new_line(new));
        let (old_text, new_text) = (&old_line[..own.cols.start], &new_line[..start]);
        let old_key = named_key(old_line, own.cols.start);
        let keeps_old = holds_words_in_order(new_text, old_text);
        let keeps_line = holds_words_in_order(new_line, old_line);
        self.segments
            .iter()
            .zip(open)
            .filter(|(rival, _)| {
                rival.line != own.line
                    && rival.mask != own.mask
                    && rival.cols.len() == own.cols.len()
                    && self.real_value(rival) != self.real_value(own)
            })
            .find(|(rival, open)| {
                let rival_line = self.old_line(rival.line);
                let rival_text = &rival_line[..rival.cols.start];
                let fits_rival = holds_words_in_order(new_text, rival_text);
                let names_rival = holds_words_in_order(new_line, rival_line)
                    && words(rival_line).any(|word| !words(old_line).any(|other| other == word));
                if !**open {
                    return (fits_rival && !keeps_old && words(rival_text).next().is_some())
                        || (names_rival && !keeps_line);
                }
                let rival_key = named_key(rival_line, rival.cols.start);
                let same_key = old_key.is_some()
                    && old_key == named_key(new_line, start)
                    && old_key != rival_key
                    && !rival_key.is_some_and(|key| {
                        words(key).next().is_some() && holds_words_in_order(new_text, key)
                    });
                let same_start = line_anchor(new_text).is_some()
                    && line_anchor(new_text) == line_anchor(old_text)
                    && line_anchor(new_text) != line_anchor(rival_text);
                let only_added = keeps_old
                    && !fits_rival
                    && words(old_text).any(|word| !words(rival_text).any(|other| other == word));
                let both_in_place = keeps_line
                    && !names_rival
                    && words(old_text).eq(words(rival_text))
                    && pairs.iter().any(|(old, paired)| {
                        *old == rival.line && (*old < own.line) == (*paired < new)
                    })
                    && !crossed(places, own.line, new);
                !(same_key || same_start || only_added || both_in_place)
            })
            .map(|(rival, _)| rival.line)
    }

    fn restore_moved(&mut self, deleted: &[usize], inserted: &[usize]) {
        let mut by_text: HashMap<&[u8], (Vec<usize>, Vec<usize>)> = HashMap::new();
        for old in deleted {
            if self.on_line(*old).next().is_some() {
                by_text.entry(self.old_line(*old)).or_default().0.push(*old);
            }
        }
        for new in inserted {
            if let Some(entry) = by_text.get_mut(self.new_line(*new)) {
                entry.1.push(*new);
            }
        }
        let moves: Vec<(usize, usize)> = by_text
            .into_values()
            .filter(|(olds, news)| olds.len() == 1 && news.len() == 1)
            .map(|(olds, news)| (olds[0], news[0]))
            .collect();
        for (old, new) in moves {
            self.restore_equal(old, new);
        }
    }

    fn hunk_pairs(
        &self,
        deleted: &[usize],
        inserted: &[usize],
    ) -> Result<Vec<(usize, usize)>, MaskedRunRefusal> {
        if let ([old], [new]) = (deleted, inserted) {
            if self.filled.contains_key(new) {
                return Ok(Vec::new());
            }
            let mut segments = self.on_line(*old);
            let new_text = self.new_line(*new);
            let new_runs = star_runs(new_text, &[]);
            let (Some(at), Some(run)) = (segments.next(), new_runs.first()) else {
                return Ok(Vec::new());
            };
            let segment = &self.segments[at];
            let old_text = self.old_line(*old);
            let old_prefix = &old_text[..segment.cols.start];
            let new_prefix = &new_text[..run.start];
            let separator = value_separator(old_prefix);
            if old_prefix.trim_ascii() == new_prefix.trim_ascii()
                || (separator.is_some() && separator == value_separator(new_prefix))
            {
                return Ok(vec![(*old, *new)]);
            }
            let mask = &self.masks[segment.mask];
            if mask.rule_id == super::CONTEXT_ASSIGNMENT_RULE_ID
                && mask.key_name.is_some()
                && separator.is_some()
                && segments.next().is_none()
                && new_runs.len() == 1
                && run.len() == segment.cols.len()
                && new_prefix.last().is_some_and(|quote| {
                    super::masking::is_quote(*quote) && old_prefix.last() == Some(quote)
                })
                && old_text[segment.cols.end..] == new_text[run.end..]
            {
                let mut refusal = self.refusal(*new, run, segment, false);
                refusal.undetected = true;
                return Err(refusal);
            }
            return Ok(Vec::new());
        }
        let old_anchors = unique_anchors(deleted.iter().map(|&line| {
            let anchor = self
                .on_line(line)
                .next()
                .and_then(|at| line_anchor(&self.old_line(line)[..self.segments[at].cols.start]));
            (line, anchor)
        }));
        let new_anchors = unique_anchors(inserted.iter().filter_map(|&line| {
            let text = self.new_line(line);
            let at = text.iter().position(|byte| *byte == MASK_BYTE)?;
            (!self.filled.contains_key(&line)).then_some((line, line_anchor(&text[..at])))
        }));
        let mut pairs: Vec<_> = old_anchors
            .into_iter()
            .filter_map(|(anchor, old)| Some((old?, new_anchors.get(anchor).copied().flatten()?)))
            .collect();
        pairs.sort_unstable();
        Ok(pairs)
    }

    fn real_line(&self, index: usize) -> &[u8] {
        &self.current[self.old_lines[index].clone()]
    }

    fn multiline_refusal(&self) -> Option<MaskedRunRefusal> {
        let mut retained = vec![None; self.masks.len()];
        for (segment, destination) in self.segments.iter().zip(&self.restored) {
            let Some((line, column)) = *destination else {
                continue;
            };
            if let Some((previous, previous_line, previous_column)) =
                retained[segment.mask].replace((segment, line, column))
            {
                let old_start = self.old_lines[previous.line].start + previous.cols.start;
                let old_end = self.old_lines[segment.line].start + segment.cols.start;
                let new_start = self.new_lines[previous_line].start + previous_column;
                let new_end = self.new_lines[line].start + column;
                if self.out.get(new_start..new_end) != Some(&self.current[old_start..old_end]) {
                    return Some(self.refusal(line, &(column..column), segment, false));
                }
            }
        }
        self.open_segments().into_iter().find_map(|segment| {
            let (_, line, column) = retained[segment.mask]?;
            Some(self.refusal(line, &(column..column), segment, false))
        })
    }

    fn twin_refusal(
        &self,
        kept: &[(usize, usize)],
        equal_olds: &[usize],
        deleted: &[usize],
    ) -> Option<MaskedRunRefusal> {
        let open_on = |line: usize| {
            self.segments
                .iter()
                .zip(&self.restored)
                .any(|(segment, done)| segment.line == line && done.is_none())
        };
        for &(old, new) in kept {
            let Some(segment) = self
                .segments
                .iter()
                .zip(&self.restored)
                .find(|(segment, done)| segment.line == old && done.is_some())
                .map(|(segment, _)| segment)
            else {
                continue;
            };
            let twin = deleted.iter().copied().find(|gone| {
                let (low, high) = (old.min(*gone), old.max(*gone));
                open_on(*gone)
                    && self.old_line(*gone) == self.old_line(old)
                    && self.real_line(*gone) != self.real_line(old)
                    && !equal_olds.iter().any(|line| low < *line && *line < high)
            });
            if let Some(twin) = twin {
                let mask = &self.masks[segment.mask];
                return Some(MaskedRunRefusal {
                    new_line: u32::try_from(new + 1).unwrap_or(u32::MAX),
                    column: u32::try_from(segment.cols.start + 1).unwrap_or(u32::MAX),
                    mask_line: u32::try_from(old + 1).unwrap_or(mask.line),
                    key_name: mask.key_name.clone(),
                    shape: mask.shape.clone(),
                    copied: false,
                    twin_line: Some(u32::try_from(twin + 1).unwrap_or(u32::MAX)),
                    rival_line: None,
                    literal_hint: false,
                    undetected: false,
                });
            }
        }
        None
    }

    fn open_segments(&self) -> Vec<&Segment> {
        self.segments
            .iter()
            .zip(&self.restored)
            .filter(|(_, done)| done.is_none())
            .map(|(segment, _)| segment)
            .collect()
    }

    fn anchored_leftover(
        &self,
        new_line: usize,
        run: &Range<usize>,
        old: usize,
    ) -> Option<&Segment> {
        let (old_text, line) = (self.old_line(old), self.new_line(new_line));
        let (prefix, suffix) = common_ends(old_text, line);
        self.open_segments()
            .into_iter()
            .filter(|segment| segment.line == old)
            .find(|segment| {
                let start_hit = segment.cols.start <= prefix && run.contains(&segment.cols.start);
                let end_hit = old_text.len() - segment.cols.end <= suffix
                    && (line.len() + segment.cols.end)
                        .checked_sub(old_text.len() + 1)
                        .is_some_and(|last| run.contains(&last));
                start_hit || end_hit
            })
    }

    fn loose_leftover(&self, run: &Range<usize>) -> Option<(&Segment, bool)> {
        let open = self.open_segments();
        let same_length = |segment: &&Segment| segment.cols.len() == run.len();
        if let Some(segment) = open.iter().copied().find(same_length) {
            return Some((segment, false));
        }
        if let Some(segment) = self.segments.iter().find(same_length) {
            return Some((segment, true));
        }
        (run.len() >= LOOSE_RUN_MIN_BYTES)
            .then(|| open.first().map(|segment| (*segment, false)))
            .flatten()
    }

    fn refusal(
        &self,
        new_line: usize,
        run: &Range<usize>,
        segment: &Segment,
        copied: bool,
    ) -> MaskedRunRefusal {
        let mask = &self.masks[segment.mask];
        MaskedRunRefusal {
            new_line: u32::try_from(new_line + 1).unwrap_or(u32::MAX),
            column: u32::try_from(run.start + 1).unwrap_or(u32::MAX),
            mask_line: u32::try_from(segment.line + 1).unwrap_or(mask.line),
            key_name: mask.key_name.clone(),
            shape: mask.shape.clone(),
            copied,
            twin_line: None,
            rival_line: None,
            literal_hint: false,
            undetected: false,
        }
    }
}

pub fn restore_masked_runs(
    current: &[u8],
    masks: &[MaskSpan],
    new: &[u8],
) -> Result<Option<Vec<u8>>, MaskedRunRefusal> {
    restore_tied_runs(current, masks, new).or_else(|refusal| {
        if refusal.rival_line.is_some() {
            return Err(refusal);
        }
        restore_only_edited_line(current, masks, new)
            .map(Some)
            .ok_or(refusal)
    })
}

/// Restores the runs when the edit changed exactly one line that holds masked
/// values, only added to it, and no other line could be the source instead.
fn restore_only_edited_line(current: &[u8], masks: &[MaskSpan], new: &[u8]) -> Option<Vec<u8>> {
    let (mut restorer, ops) = restorer_for(current, masks, new);
    let mut hunk = 0;
    let mut deleted = Vec::new();
    let mut inserted = Vec::new();
    for op in &ops {
        match *op {
            Op::Equal(old, new) => {
                hunk += 1;
                restorer.restore_equal(old, new);
            }
            Op::Delete(old) => {
                if restorer.on_line(old).next().is_some() {
                    deleted.push((hunk, old));
                }
            }
            Op::Insert(new) => {
                let masked = star_runs(restorer.new_line(new), &[]).iter().any(|run| {
                    run.len() >= LOOSE_RUN_MIN_BYTES
                        || restorer
                            .segments
                            .iter()
                            .any(|segment| segment.cols.len() == run.len())
                });
                if masked {
                    inserted.push((hunk, new));
                }
            }
        }
    }
    let (&[(old_hunk, old)], &[(new_hunk, new)]) = (deleted.as_slice(), inserted.as_slice()) else {
        return None;
    };
    let (old_text, new_text) = (restorer.old_line(old), restorer.new_line(new));
    let (old_runs, new_runs) = (star_runs(old_text, &[]), star_runs(new_text, &[]));
    if old_hunk != new_hunk
        || !old_runs
            .iter()
            .map(Range::len)
            .eq(new_runs.iter().map(Range::len))
    {
        return None;
    }
    let own: Vec<usize> = restorer.on_line(old).collect();
    let mut targets = Vec::with_capacity(own.len());
    for at in &own {
        let cols = &restorer.segments[*at].cols;
        targets.push(new_runs[old_runs.iter().position(|run| run == cols)?].clone());
    }
    let first = restorer.segments[*own.first()?].cols.start;
    let last = restorer.segments[*own.last()?].cols.end;
    let (new_first, new_last) = (targets.first()?.start, targets.last()?.end);
    if old_text[first..last] != new_text[new_first..new_last]
        || !holds_words_in_order(&new_text[..new_first], &old_text[..first])
        || !holds_words_in_order(&new_text[new_last..], &old_text[last..])
    {
        return None;
    }
    let old_key = key_before(old_text, first).map(|key| &old_text[key]);
    let new_key = key_before(new_text, new_first).map(|key| &new_text[key]);
    if own.len() > 1
        && (old_key != new_key
            || words(&old_text[..first]).last() != words(&new_text[..new_first]).last())
    {
        return None;
    }
    let rival = restorer.segments.iter().any(|segment| {
        let text = restorer.old_line(segment.line);
        segment.line != old
            && own
                .iter()
                .any(|at| restorer.segments[*at].cols.len() == segment.cols.len())
            && holds_words_in_order(new_text, text)
            && (!holds_words_in_order(old_text, text) || holds_words_in_order(text, old_text))
    });
    if rival {
        return None;
    }
    let places = restorer.places(&ops);
    for (at, cols) in own.into_iter().zip(targets) {
        restorer.fill(at, new, cols);
    }
    (restorer.swapped_section(&places).is_none()
        && restorer.open_segments().is_empty()
        && restorer.multiline_refusal().is_none())
    .then_some(restorer.out)
}

fn restorer_for<'a>(
    current: &'a [u8],
    masks: &'a [MaskSpan],
    new: &[u8],
) -> (Restorer<'a>, Vec<Op>) {
    let served = apply_masks(current, masks);
    let old_lines = line_ranges(&served);
    let new_lines = line_ranges(new);
    let segments = segments(masks, &old_lines);
    let ops = {
        let old: Vec<&[u8]> = old_lines.iter().map(|line| &served[line.clone()]).collect();
        let new_text: Vec<&[u8]> = new_lines.iter().map(|line| &new[line.clone()]).collect();
        diff_lines(&old, &new_text)
    };
    let restorer = Restorer {
        current,
        masks,
        restored: vec![None; segments.len()],
        old_lines,
        new_lines,
        served,
        segments,
        out: new.to_vec(),
        filled: HashMap::new(),
    };
    (restorer, ops)
}

fn restore_tied_runs(
    current: &[u8],
    masks: &[MaskSpan],
    new: &[u8],
) -> Result<Option<Vec<u8>>, MaskedRunRefusal> {
    let (mut restorer, ops) = restorer_for(current, masks, new);
    let mut equal = Vec::new();
    let mut hunks = Vec::new();
    let mut hunk = (Vec::new(), Vec::new());
    for op in &ops {
        match *op {
            Op::Equal(old, new) => {
                if !hunk.0.is_empty() || !hunk.1.is_empty() {
                    hunks.push(std::mem::take(&mut hunk));
                }
                restorer.restore_equal(old, new);
                equal.push((old, new));
            }
            Op::Delete(old) => hunk.0.push(old),
            Op::Insert(new) => hunk.1.push(new),
        }
    }
    if !hunk.0.is_empty() || !hunk.1.is_empty() {
        hunks.push(hunk);
    }
    let deleted: Vec<_> = hunks
        .iter()
        .flat_map(|(old, _)| old.iter().copied())
        .collect();
    let inserted: Vec<_> = hunks
        .iter()
        .flat_map(|(_, new)| new.iter().copied())
        .collect();
    let places = restorer.places(&ops);
    restorer.restore_moved(&deleted, &inserted);
    let mut pairs = Vec::new();
    for (old, new) in &hunks {
        pairs.extend(restorer.hunk_pairs(old, new)?);
    }
    let open: Vec<bool> = restorer.restored.iter().map(Option::is_none).collect();
    for (old, new) in &pairs {
        restorer.restore_paired(*old, *new, &open, &pairs, &places)?;
    }
    if let Some(refusal) = restorer.swapped_section(&places) {
        return Err(refusal);
    }
    let equal_olds: Vec<usize> = equal.iter().map(|(old, _)| *old).collect();
    let kept: Vec<(usize, usize)> = equal.iter().chain(&pairs).copied().collect();
    if let Some(refusal) = restorer.twin_refusal(&kept, &equal_olds, &deleted) {
        return Err(refusal);
    }
    if let Some(refusal) = restorer.multiline_refusal() {
        return Err(refusal);
    }
    let mut literal: HashMap<usize, usize> = HashMap::new();
    for old in deleted {
        let covered: Vec<Range<usize>> = restorer
            .segments
            .iter()
            .filter(|segment| segment.line == old)
            .map(|segment| segment.cols.clone())
            .collect();
        for run in star_runs(restorer.old_line(old), &covered) {
            *literal.entry(run.len()).or_default() += 1;
        }
    }
    let paired: HashMap<_, _> = pairs.into_iter().map(|(old, new)| (new, old)).collect();
    for new_line in inserted {
        let filled = restorer.filled.get(&new_line).cloned().unwrap_or_default();
        for run in star_runs(restorer.new_line(new_line), &filled) {
            if let Some(segment) = paired
                .get(&new_line)
                .and_then(|&old| restorer.anchored_leftover(new_line, &run, old))
            {
                return Err(restorer.refusal(new_line, &run, segment, false));
            }
            let leftover = restorer.loose_leftover(&run);
            if let Some((segment, false)) = leftover
                && segment.cols.len() == run.len()
            {
                let rival = restorer.open_segments().into_iter().find(|rival| {
                    rival.line != segment.line
                        && rival.cols.len() == run.len()
                        && restorer.real_value(rival) != restorer.real_value(segment)
                });
                return Err(match rival {
                    Some(rival) => restorer.rival_refusal(new_line, run.start, segment, rival.line),
                    None => restorer.refusal(new_line, &run, segment, false),
                });
            }
            if let Some(left) = literal.get_mut(&run.len())
                && *left > 0
            {
                *left -= 1;
                continue;
            }
            if let Some((segment, copied)) = leftover {
                let mut refusal = restorer.refusal(new_line, &run, segment, copied);
                refusal.literal_hint = !copied && segment.cols.len() != run.len();
                return Err(refusal);
            }
        }
    }
    let restored = restorer.restored.iter().any(Option::is_some);
    Ok(restored.then_some(restorer.out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn masks(current: &[u8]) -> Vec<MaskSpan> {
        line_ranges(current)
            .into_iter()
            .enumerate()
            .flat_map(|(index, line)| {
                starts_of(&current[line.clone()], b"fixture-").map(move |cols| {
                    let start = line.start + cols;
                    let length = current[start..line.end]
                        .iter()
                        .take_while(|byte| byte.is_ascii_alphabetic() || **byte == b'-')
                        .count();
                    MaskSpan {
                        start,
                        end: start + length,
                        rule_id: "fixture".into(),
                        line: index as u32 + 1,
                        key_name: None,
                        shape: String::new(),
                        finding_id: None,
                        plain_setting: false,
                    }
                })
            })
            .collect()
    }

    #[test]
    fn mask_restore_mixed_hunk_keeps_the_identifiable_value() {
        let current = b"KEY_A=fixture-first\nKEY_B=fixture-other\n";
        let new = b"KEY_B=************* # keep this one\n# inserted\n";
        let restored = restore_masked_runs(current, &masks(current), new)
            .expect("the unchanged key identifies the value")
            .expect("one value was retained");
        assert_eq!(
            restored,
            b"KEY_B=fixture-other # keep this one\n# inserted\n"
        );
    }

    #[test]
    fn mask_restore_mixed_hunk_rejects_ambiguous_renames() {
        let current = b"KEY_A=fixture-first\nKEY_B=fixture-other\n";
        let new = b"KEY_C=*************\nKEY_D=*************\n";
        assert!(restore_masked_runs(current, &masks(current), new).is_err());
    }

    #[test]
    fn mask_restore_single_line_refuses_an_unrelated_star_run() {
        let current = b"KEY_A=fixture-first\n";
        let new = b"# *************\n";
        assert!(restore_masked_runs(current, &masks(current), new).is_err());
    }

    fn with_values(text: &str) -> String {
        [
            "fixture-first",
            "fixture-other",
            "fixture-third",
            "fixture-fifth",
        ]
        .iter()
        .enumerate()
        .fold(text.to_string(), |text, (at, value)| {
            text.replace(&format!("@{}", at + 1), value)
        })
    }

    fn restore_numbered(old: &str, new: &str) -> Result<Option<Vec<u8>>, MaskedRunRefusal> {
        let current = with_values(old);
        let spans = masks(current.as_bytes());
        let edited = with_values(new);
        let given = apply_masks(edited.as_bytes(), &masks(edited.as_bytes()));
        restore_masked_runs(current.as_bytes(), &spans, &given)
    }

    #[test]
    fn mask_restore_serves_the_only_edited_masked_line() {
        for (old, new) in [
            ("fn a() { \"@1\" }\n", "pub fn a() { \"@1\" }\n"),
            ("fn a() { \"@1\" }\n", "#[inline]\npub fn a() { \"@1\" }\n"),
            ("fn a() { \"@1\" }\n", "fn a() { \"@1\" } // b\n"),
            ("fn a() { \"@1\" }\n", "pub fn a() { \"@1\" } // b\n"),
            (
                "char *a() { return \"@1\"; }\n",
                "static char *a() { return \"@1\"; }\n",
            ),
            (
                "fn a() { f(\"@1\", \"@2\") }\n",
                "pub fn a() { f(\"@1\", \"@2\") } // b\n",
            ),
            (
                "fn a() { \"@1\" }\nfn b() { \"@2\" }\n",
                "pub fn a() { \"@1\" }\nfn b() { \"@2\" }\n",
            ),
        ] {
            let restored = restore_numbered(old, new)
                .expect("only one masked line changed")
                .expect("the values were retained");
            assert_eq!(restored, with_values(new).as_bytes(), "{new}");
        }
    }

    #[test]
    fn mask_restore_refuses_an_edited_line_without_one_certain_source() {
        for (old, new) in [
            (
                "fn a() { \"@1\" }\nfn b() { \"@2\" }\n",
                "fn b() { \"@2\" }\nfn b() { \"@2\" }\n",
            ),
            (
                "fn a() { \"@1\" }\nfn b() { \"@2\" }\n",
                "pub fn a() { b(\"@2\") }\nfn b() { \"@2\" }\n",
            ),
            ("{ \"@1\" }\n[ \"@2\" ]\n", "x { \"@2\" }\n[ \"@2\" ]\n"),
            (
                "f(\"@1\", \"@2\") // a\ng(\"@3\", \"@4\") // b\n",
                "f(\"@1\", \"@2\") // b\n",
            ),
            ("A=@1; B=@2\n", "B=@2; B=@2\n"),
            ("A=@1; B=@2\n", "A=env; B=@2; B=@2\n"),
            ("f(\"@1\") g(\"@2\")\n", "f(x) g(\"@2\") g(\"@2\")\n"),
            (
                "fn a() { \"@1\" } // *************\n",
                "/// ************* fn a() { \"@1\" }\n",
            ),
            (
                "fn a() { \"@1\" }\nfn b(u) { \"@2\" }\n",
                "fn b() { \"@2\" } // was fn a\nfn b(u) { \"@2\" }\n",
            ),
            (
                "fn a() { \"@1\" }\n\nfn b() { \"@2\" }\n",
                "pub fn b() { \"@2\" }\n\npub fn a() { \"@1\" }\n",
            ),
            (
                "fn a() { \"@1\" }\n\nfn b() { \"@2\" }\n",
                "pub fn b() { \"@2\" }\n\n",
            ),
            ("fn a() { \"@1\" }\n", "fn b() { \"@1\" }\n"),
            ("fn a() { \"@1\" }\n", "pub fn a() { \"*@1\" }\n"),
            ("fn a() { \"@1\" }\n", "pub fn a() { \"**********\" }\n"),
            ("fn a() { \"@1\" }\n", "pub fn a() { f(\"@1\", \"@1\") }\n"),
            ("fn a() { \"@1\" }\n", "pub fn a() { b }\n// \"@1\"\n"),
        ] {
            assert!(restore_numbered(old, new).is_err(), "{new}");
        }
    }

    #[test]
    fn mask_restore_refuses_when_another_line_could_own_the_value() {
        for (old, new) in [
            (
                "A = \"@1\"\n\nB = \"@2\"\n",
                "export B = \"@2\"\n\nexport A = \"@1\"\n",
            ),
            (
                "A: \"@1\"\n\nB: \"@2\"\n",
                "B: \"@2\" # b\n\nA: \"@1\" # a\n",
            ),
            ("a(\"@1\")\n\nb(\"@2\")\n", "x.b(\"@2\")\n\nx.a(\"@1\")\n"),
            (
                "const A: &str = \"@1\";\n\nconst B: &str = \"@2\";\n",
                "pub const B: &str = \"@2\";\n\npub const A: &str = \"@1\";\n",
            ),
            (
                "const A: &str = \"@1\";\n\nlet b = \"@2\";\n",
                "const b: &str = \"@2\";\n\n",
            ),
            (
                "A = \"@1\"\n\nB = \"@2\"\n\nC = \"@3\"\n",
                "export B = \"@2\"\n\nexport C = \"@3\"\n\nexport A = \"@1\"\n",
            ),
            ("A = \"@1\"\n\nB = \"@2\"\n", "B = \"@2\" # b\n\n"),
            ("A = \"@1\"\n\nB = \"@2\"\n", "C = \"@2\"\n\nD = \"@1\"\n"),
            ("A = \"@1\"\nB = \"@2\"\n", "B = \"@2\"\nB = \"@2\"\n"),
            ("A = \"@1\"\nB = \"@2\"\n", "B = \"@2\" # b\nB = \"@2\"\n"),
            (
                "const A: &str = \"@1\";\nconst B: &str = \"@2\";\n",
                "const B: &str = \"@2\";\nconst B: &str = \"@2\";\n",
            ),
            (
                "return \"@1\" // a\nx\n\nreturn \"@2\" // b\ny\n",
                "return \"@2\" // b c\nz\n\nreturn \"@1\" // a c\nw\n",
            ),
            (
                "return \"@1\" // a\nx\n\nreturn \"@2\" // b\ny\n",
                "return \"@2\" // b c\nz\n\nw\n",
            ),
            (
                "A = \"@1\"\nx\nB = \"@2\"\n",
                "B = \"@2\" # b\ny\nB = \"@2\"\n",
            ),
        ] {
            assert!(restore_numbered(old, new).is_err(), "{new}");
        }
    }

    #[test]
    fn mask_restore_refuses_values_of_swapped_sections() {
        for (old, new) in [
            (
                "dev:\n  pw: @1\n\nprod:\n  pw: @2\n",
                "prod:\n  pw: @2\n\ndev:\n  pw: @1\n",
            ),
            (
                "dev:\n  pw: @1\n\nprod:\n  pw: @2\n",
                "prod: # p\n  pw: @2\n\ndev: # d\n  pw: @1\n",
            ),
            (
                "dev:\n  pw: @1\n\nprod:\n  pw: @2\n",
                "prod: # moved above dev\n  pw: @2\n\ndev: # moved below prod\n  pw: @1\n",
            ),
            (
                "env dev:\n  pw: @1\n\nenv prod:\n  pw: @2\n",
                "env prod: # above dev\n  pw: @2\n\nenv dev: # below prod\n  pw: @1\n",
            ),
            (
                "app:\n  pw: @1\n\napp dev:\n  pw: @2\n",
                "app dev:\n  pw: @2\n\napp:\n  pw: @1\n",
            ),
            (
                "[dev]\npw = \"@1\"\n\n[prod]\npw = \"@2\"\n",
                "[prod]\npw = \"@2\"\n\n[dev]\npw = \"@1\"\n",
            ),
            (
                "{\n\"dev\": {\n\"pw\": \"@1\"\n},\n\"prod\": {\n\"pw\": \"@2\"\n}\n}\n",
                "{\n\"prod\": {\n\"pw\": \"@2\"\n},\n\"dev\": {\n\"pw\": \"@1\"\n}\n}\n",
            ),
            (
                "dev:\n  pw: @1\n\nprod:\n  pw: @2\n",
                "prod:\n    pw: @2\n\ndev:\n    pw: @1\n",
            ),
            ("pw: @1\n\npw: @2\n", "  pw: @2\n\n"),
            ("pw: @1\n\npw: @2 # old\n", "pw: @2 # old x\n\n  pw: @1\n"),
            (
                "login(\"@1\") # dev\nlogin(\"@2\") # prod\n",
                "login(\"@2\") # prod\nlogin(\"@2\") # prod\n",
            ),
            (
                "const A: &str = \"@1\";\n\nlet b: String = \"@2\";\n",
                "const b: &str = \"@2\";\n\n",
            ),
            (
                "const A: &'static str = \"@1\";\n\nlet b: String = \"@2\";\n",
                "static b: &'static str = \"@2\";\n\n",
            ),
        ] {
            let refusal = restore_numbered(old, new).expect_err(new);
            assert!(refusal.rival_line.is_some(), "{new}: {refusal:?}");
        }
    }

    #[test]
    fn mask_restore_refuses_swapped_sections_without_a_blank_line_between() {
        let body: String = (0..2200).map(|at| format!("line {at}\n")).collect();
        for (dev, prod) in [
            ("dev:\n  pw: ", "prod:\n  pw: "),
            ("dev:\n  user: app\n  pw: ", "prod:\n  user: app\n  pw: "),
            ("[dev]\npw = ", "[prod]\npw = "),
            ("# dev\nPW=", "# prod\nPW="),
        ] {
            for between in ["", "\n", body.as_str()] {
                let old = format!("{dev}@1\n{between}{prod}@2\n");
                for new in [
                    format!("{prod}@2\n{between}{dev}@1\n"),
                    format!("{prod}env\n{between}{dev}@1\n"),
                ] {
                    let refusal = restore_numbered(&old, &new)
                        .expect_err("the value may belong to the other section");
                    assert!(refusal.rival_line.is_some(), "{refusal:?}");
                }
            }
        }
    }

    #[test]
    fn mask_restore_serves_moves_that_leave_the_masked_sections_alone() {
        let sections = "dev:\n  pw: @1\nprod:\n  pw: @2\n";
        let body: String = (0..2200).map(|at| format!("line {at}\n")).collect();
        for (old, new) in [
            (
                format!("one\ntwo\n{sections}"),
                format!("two\none\n{sections}"),
            ),
            (
                format!("{sections}one\ntwo\n"),
                format!("{sections}two\none\n"),
            ),
            (
                format!("dev:\n  pw: @1\n{body}prod:\n  pw: @2\n"),
                format!("dev:\n  pw: @1\nfirst\n{body}last\nprod:\n  pw: @2\n"),
            ),
        ] {
            let restored = restore_numbered(&old, &new)
                .expect("the sections kept their order")
                .expect("the values were retained");
            assert_eq!(restored, with_values(&new).as_bytes());
        }
    }

    #[test]
    fn mask_restore_serves_a_large_edit_on_one_side_of_the_masked_lines() {
        let top = "dev:\n  pw: @1\n\nprod:\n  pw: @2\n";
        let body: String = (0..2200).map(|at| format!("line {at}\n")).collect();
        let new = format!("{top}first\n{body}last\n");
        let restored = restore_numbered(&format!("{top}{body}"), &new)
            .expect("nothing moved across the masked lines")
            .expect("the values were retained");
        assert_eq!(restored, with_values(&new).as_bytes());
    }

    #[test]
    fn mask_restore_names_both_lines_that_could_own_the_value() {
        let message = restore_numbered(
            "dev:\n  pw: @1\n\nprod:\n  pw: @2\n",
            "prod:\n  pw: @2\n\ndev:\n  pw: @1\n",
        )
        .expect_err("the sections are swapped")
        .render("app.yml");
        assert!(message.contains("from line 2 or"), "{message}");
        assert!(message.contains("from line 5"), "{message}");
        assert!(message.contains("per edit"), "{message}");
        assert!(message.contains("Nothing was written"), "{message}");
        assert!(!message.contains("fixture-"), "{message}");
    }

    #[test]
    fn mask_restore_keeps_values_their_own_line_still_names() {
        for (old, new) in [
            (
                "dev:\n  pw: @1\n\nprod:\n  pw: @2\n",
                "dev:\n    pw: @1\n\nprod:\n    pw: @2\n",
            ),
            (
                "dev:\n  pw: @1\n\nprod:\n  pw: @2\n",
                "dev:\n#  pw: @1\n\nprod:\n#  pw: @2\n",
            ),
            (
                "dev:\n  pw: @1\n\nprod:\n  pw: @2\n",
                "dev: # d\n  pw: @1\n\nprod: # p\n  pw: @2\n",
            ),
            ("dev:\n  pw: @1\n\nprod:\n  pw: @2\n", "prod:\n  pw: @2\n"),
            (
                "login(\"@1\") # dev\nlogin(\"@2\") # prod\n",
                "login(\"@1\") # test\nlogin(\"@2\") # prod\n",
            ),
            (
                "const A: &str = \"@1\";\n\nlet b: String = \"@2\";\n",
                "const A: Key = \"@1\";\n\nlet b: Key = \"@2\";\n",
            ),
            (
                "A = \"@1\"\n\nB = \"@2\"\n",
                "export A = \"@1\"\n\nexport B = \"@2\" # b\n",
            ),
            (
                "export A = \"@1\"\n\nexport B = \"@2\"\n",
                "A = \"@1\"\n\nB = \"@2\"\n",
            ),
            ("a(\"@1\")\n\nb(\"@2\")\n", "x.a(\"@1\")\n\nx.b(\"@2\")\n"),
            (
                "const A: &str = \"@1\";\n\nconst B: &str = \"@2\";\n",
                "pub const A: &str = \"@1\";\n\npub const B: &str = \"@2\";\n",
            ),
            ("A = \"@1\"\n\nB = \"@2\"\n", "B = \"@2\"\n\nA = \"@1\"\n"),
            (
                "A = \"@1\"\nB = \"@2\"\n",
                "B = \"@2\" # b\nA = \"@1\" # a\n",
            ),
            ("A = \"@1\"\nB = \"@2\"\n", "C = \"@1\"\nB = \"@2\"\n"),
            (
                "K = \"@1\" # a\n\nK = \"@2\"\n",
                "K = \"@1\" # c\n\nK = \"@2\"\n",
            ),
        ] {
            let restored = restore_numbered(old, new)
                .expect("each value is named by its own line")
                .expect("the values were retained");
            assert_eq!(restored, with_values(new).as_bytes(), "{new}");
        }
    }

    #[test]
    fn mask_restore_changed_line_keeps_each_swapped_binding_with_its_value() {
        let current = b"KEY_A=fixture-first; KEY_B=fixture-other\n";
        let new = b"KEY_B=*************; KEY_A=*************\n";
        let restored = restore_masked_runs(current, &masks(current), new)
            .expect("different binding names identify both values")
            .expect("the values were retained");
        assert_eq!(restored, b"KEY_B=fixture-other; KEY_A=fixture-first\n");
    }

    #[test]
    fn mask_restore_changed_line_refuses_ambiguous_repeated_bindings() {
        let current = b"KEY_A=fixture-first; KEY_A=fixture-other\n";
        let new = b"KEY_A=*************;  KEY_A=*************\n";
        assert!(restore_masked_runs(current, &masks(current), new).is_err());
    }

    #[test]
    fn mask_restore_refuses_keeping_only_part_of_a_multiline_value() {
        let current = b"KEY_A=fixture-first\nfixture-other\n";
        let mut spans = masks(current);
        let continuation = spans.pop().unwrap();
        spans[0].end = continuation.end;
        let new = b"KEY_A=*************\n";
        assert!(restore_masked_runs(current, &spans, new).is_err());
    }

    #[test]
    fn mask_restore_refuses_reordering_multiline_value_continuations() {
        let current = b"KEY_A=fixture-first\nfixture-four\nfixture-other\n";
        let mut spans = masks(current);
        spans[0].end = spans[2].end;
        spans.truncate(1);

        let reordered = b"KEY_A=*************\n*************\n************\n";
        assert!(restore_masked_runs(current, &spans, reordered).is_err());
        let moved = b"# before\nKEY_A=*************\n************\n*************\n";
        let restored = restore_masked_runs(current, &spans, moved)
            .unwrap()
            .unwrap();
        assert_eq!(
            restored,
            b"# before\nKEY_A=fixture-first\nfixture-four\nfixture-other\n"
        );
    }
}
