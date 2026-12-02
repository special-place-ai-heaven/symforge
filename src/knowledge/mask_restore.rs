use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;

use super::masking::{
    MASK_BYTE, MaskSpan, apply_masks, compute_detected_masks, compute_restore_masks,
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
             masks a secret is written back as the real value when the whole run stays on its \
             line, even if other text on that line or around it changes. Keep that run whole \
             on its line, or replace the whole run with new text, for example an environment \
             variable lookup.{literal} Nothing was written.",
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

struct Restorer<'a> {
    current: &'a [u8],
    masks: &'a [MaskSpan],
    old_lines: Vec<Range<usize>>,
    new_lines: Vec<Range<usize>>,
    served: Vec<u8>,
    segments: Vec<Segment>,
    restored: Vec<bool>,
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

    fn on_line(&self, line: usize) -> Vec<usize> {
        (0..self.segments.len())
            .filter(|at| self.segments[*at].line == line && !self.restored[*at])
            .collect()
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
        self.filled.entry(new_line).or_default().push(cols);
        self.restored[segment] = true;
    }

    fn restore_equal(&mut self, old: usize, new: usize) {
        for segment in self.on_line(old) {
            let cols = self.segments[segment].cols.clone();
            self.fill(segment, new, cols);
        }
    }

    fn restore_paired(&mut self, old: usize, new: usize) {
        let on_line = self.on_line(old);
        let refs: Vec<&Segment> = on_line.iter().map(|at| &self.segments[*at]).collect();
        let targets = paired_targets(self.old_line(old), self.new_line(new), &refs);
        for (segment, target) in on_line.into_iter().zip(targets) {
            if let Some(cols) = target {
                self.fill(segment, new, cols);
            }
        }
    }

    fn restore_moved(&mut self, deleted: &[usize], inserted: &[usize]) {
        let mut by_text: HashMap<&[u8], (Vec<usize>, Vec<usize>)> = HashMap::new();
        for old in deleted {
            if !self.on_line(*old).is_empty() {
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

    fn real_line(&self, index: usize) -> &[u8] {
        &self.current[self.old_lines[index].clone()]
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
                .any(|(segment, done)| segment.line == line && !done)
        };
        for &(old, new) in kept {
            let Some(segment) = self
                .segments
                .iter()
                .zip(&self.restored)
                .find(|(segment, done)| segment.line == old && **done)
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
            .filter(|(_, done)| !**done)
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
    let served = apply_masks(current, masks);
    let old_lines = line_ranges(&served);
    let new_lines = line_ranges(new);
    let segments = segments(masks, &old_lines);
    let ops = {
        let old: Vec<&[u8]> = old_lines.iter().map(|line| &served[line.clone()]).collect();
        let new_text: Vec<&[u8]> = new_lines.iter().map(|line| &new[line.clone()]).collect();
        diff_lines(&old, &new_text)
    };
    let mut restorer = Restorer {
        current,
        masks,
        restored: vec![false; segments.len()],
        old_lines,
        new_lines,
        served,
        segments,
        out: new.to_vec(),
        filled: HashMap::new(),
    };
    let (mut deleted, mut inserted, mut pairs) = (Vec::new(), Vec::new(), Vec::new());
    let mut equal = Vec::new();
    let mut hunk: (Vec<usize>, Vec<usize>) = (Vec::new(), Vec::new());
    let mut close = |hunk: &mut (Vec<usize>, Vec<usize>), pairs: &mut Vec<(usize, usize)>| {
        let shared = hunk.0.len().min(hunk.1.len());
        pairs.extend(hunk.0.iter().copied().zip(hunk.1.iter().copied()));
        deleted.extend(hunk.0.drain(..).skip(shared));
        inserted.extend(hunk.1.drain(..).skip(shared));
    };
    for op in &ops {
        match *op {
            Op::Equal(old, new) => {
                close(&mut hunk, &mut pairs);
                restorer.restore_equal(old, new);
                equal.push((old, new));
            }
            Op::Delete(old) => hunk.0.push(old),
            Op::Insert(new) => hunk.1.push(new),
        }
    }
    close(&mut hunk, &mut pairs);
    for (old, new) in &pairs {
        restorer.restore_paired(*old, *new);
    }
    restorer.restore_moved(&deleted, &inserted);
    let equal_olds: Vec<usize> = equal.iter().map(|(old, _)| *old).collect();
    let kept: Vec<(usize, usize)> = equal.iter().chain(&pairs).copied().collect();
    if let Some(refusal) = restorer.twin_refusal(&kept, &equal_olds, &deleted) {
        return Err(refusal);
    }
    let mut literal: HashMap<usize, usize> = HashMap::new();
    for old in pairs
        .iter()
        .map(|(old, _)| *old)
        .chain(deleted.iter().copied())
    {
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
    let changed = pairs
        .iter()
        .map(|(old, new)| (*new, Some(*old)))
        .chain(inserted.iter().map(|new| (*new, None)));
    let mut changed: Vec<(usize, Option<usize>)> = changed.collect();
    changed.sort_unstable();
    for (new_line, paired) in changed {
        let filled = restorer.filled.get(&new_line).cloned().unwrap_or_default();
        for run in star_runs(restorer.new_line(new_line), &filled) {
            if let Some(segment) =
                paired.and_then(|old| restorer.anchored_leftover(new_line, &run, old))
            {
                return Err(restorer.refusal(new_line, &run, segment, false));
            }
            if let Some(left) = literal.get_mut(&run.len())
                && *left > 0
            {
                *left -= 1;
                continue;
            }
            if let Some((segment, copied)) = restorer.loose_leftover(&run) {
                let mut refusal = restorer.refusal(new_line, &run, segment, copied);
                refusal.literal_hint = !copied && segment.cols.len() != run.len();
                return Err(refusal);
            }
        }
    }
    let restored = restorer.restored.iter().any(|done| *done);
    Ok(restored.then_some(restorer.out))
}
