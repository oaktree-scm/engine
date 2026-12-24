use oaktree_core::diff::{line_text, split_lines_bytes};
use oaktree_core::{DiffOp, histogram_diff_lines};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictHunk {
    pub base_start_line: usize,
    pub base_lines: Vec<String>,
    pub ours_lines: Vec<String>,
    pub theirs_lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextMergeResult {
    Clean(Vec<u8>),
    Conflicted {
        rendered_with_markers: Vec<u8>,
        hunks: Vec<ConflictHunk>,
    },
}

#[derive(Clone)]
struct EditSpan<'a> {
    base_start: usize,
    base_end: usize,
    replacement: Vec<&'a [u8]>,
}

struct LineWriter<'a> {
    out: Vec<u8>,
    line_ending: &'a [u8],
}

impl LineWriter<'_> {
    fn push(&mut self, line: &[u8]) {
        if self.out.last().is_some_and(|b| *b != b'\n') {
            self.out.extend_from_slice(self.line_ending);
        }
        self.out.extend_from_slice(line);
    }

    fn push_all(&mut self, lines: &[&[u8]]) {
        for line in lines {
            self.push(line);
        }
    }

    fn push_marker(&mut self, marker: &[u8]) {
        self.push(marker);
        self.out.extend_from_slice(self.line_ending);
    }
}

fn dominant_line_ending(lines: &[&[u8]]) -> &'static [u8] {
    let crlf = lines.iter().filter(|l| l.ends_with(b"\r\n")).count();
    if crlf * 2 > lines.len() {
        b"\r\n"
    } else {
        b"\n"
    }
}

fn display_lines(lines: &[&[u8]]) -> Vec<String> {
    lines
        .iter()
        .map(|l| String::from_utf8_lossy(line_text(l)).into_owned())
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TextMergeOptions {
    pub combine_rust_additions: bool,
    pub theirs_is_mine: bool,
}

const MINE: &str = "mine";
const THEIRS: &str = "theirs";

pub fn has_conflict_markers(bytes: &[u8]) -> bool {
    let mut lines = bytes.split(|b| *b == b'\n').map(line_text);
    let is_side = |line: &[u8], mark: &str| {
        [MINE, THEIRS].iter().any(|side| line == format!("{mark} {side}").as_bytes())
    };
    lines.any(|line| is_side(line, "<<<<<<<"))
        && lines.any(|line| line == b"=======")
        && lines.any(|line| is_side(line, ">>>>>>>"))
}

pub fn merge_text_three_way(base: &[u8], ours: &[u8], theirs: &[u8]) -> TextMergeResult {
    merge_text_three_way_opts(base, ours, theirs, TextMergeOptions::default())
}

pub fn merge_text_three_way_opts(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    options: TextMergeOptions,
) -> TextMergeResult {
    let (above, below) = if options.theirs_is_mine { (THEIRS, MINE) } else { (MINE, THEIRS) };
    if ours == theirs || base == theirs {
        return TextMergeResult::Clean(ours.to_vec());
    }
    if base == ours {
        return TextMergeResult::Clean(theirs.to_vec());
    }

    let base_lines = split_lines_bytes(base);
    let ours_lines = split_lines_bytes(ours);
    let theirs_lines = split_lines_bytes(theirs);
    let ours_edits = extract_edits(base, ours, &ours_lines);
    let theirs_edits = extract_edits(base, theirs, &theirs_lines);

    let mut writer = LineWriter {
        out: Vec::with_capacity(ours.len().max(theirs.len())),
        line_ending: dominant_line_ending(&ours_lines),
    };
    let mut hunks: Vec<ConflictHunk> = Vec::new();
    let mut base_pos = 0usize;
    let mut io = 0usize;
    let mut it = 0usize;

    while io < ours_edits.len() || it < theirs_edits.len() {
        let single = match (ours_edits.get(io), theirs_edits.get(it)) {
            (Some(o), None) => Some((o, true)),
            (None, Some(t)) => Some((t, false)),
            (Some(o), Some(t)) if strictly_before(o, t) => Some((o, true)),
            (Some(o), Some(t)) if strictly_before(t, o) => Some((t, false)),
            _ => None,
        };
        if let Some((edit, from_ours)) = single {
            writer.push_all(&base_lines[base_pos..edit.base_start]);
            writer.push_all(&edit.replacement);
            base_pos = edit.base_end;
            if from_ours {
                io += 1;
            } else {
                it += 1;
            }
            continue;
        }

        let start = ours_edits[io].base_start.min(theirs_edits[it].base_start);
        let mut end = ours_edits[io].base_end.max(theirs_edits[it].base_end);
        let (first_o, first_t) = (io, it);
        io += 1;
        it += 1;
        loop {
            let before = (io, it);
            while io < ours_edits.len() && ours_edits[io].base_start < end {
                end = end.max(ours_edits[io].base_end);
                io += 1;
            }
            while it < theirs_edits.len() && theirs_edits[it].base_start < end {
                end = end.max(theirs_edits[it].base_end);
                it += 1;
            }
            if before == (io, it) {
                break;
            }
        }

        writer.push_all(&base_lines[base_pos..start]);
        let ours_region = region_lines(&base_lines, start, end, &ours_edits[first_o..io]);
        let theirs_region = region_lines(&base_lines, start, end, &theirs_edits[first_t..it]);
        base_pos = end;

        if ours_region == theirs_region {
            writer.push_all(&ours_region);
        } else if options.combine_rust_additions
            && start == end
            && let Some(combined) = combine_rust_items(&ours_region, &theirs_region)
        {
            writer.push_all(&combined);
        } else {
            writer.push_marker(format!("<<<<<<< {above}").as_bytes());
            writer.push_all(&ours_region);
            writer.push_marker(b"=======");
            writer.push_all(&theirs_region);
            writer.push_marker(format!(">>>>>>> {below}").as_bytes());
            hunks.push(ConflictHunk {
                base_start_line: start + 1,
                base_lines: display_lines(&base_lines[start..end]),
                ours_lines: display_lines(&ours_region),
                theirs_lines: display_lines(&theirs_region),
            });
        }
    }
    writer.push_all(&base_lines[base_pos..]);

    if hunks.is_empty() {
        TextMergeResult::Clean(writer.out)
    } else {
        TextMergeResult::Conflicted {
            rendered_with_markers: writer.out,
            hunks,
        }
    }
}

fn strictly_before(a: &EditSpan<'_>, b: &EditSpan<'_>) -> bool {
    if a.base_start == a.base_end && b.base_start == b.base_end {
        a.base_start < b.base_start
    } else {
        a.base_end <= b.base_start
    }
}

fn region_lines<'a>(
    base_lines: &[&'a [u8]],
    start: usize,
    end: usize,
    edits: &[EditSpan<'a>],
) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    let mut cursor = start;
    for edit in edits {
        out.extend_from_slice(&base_lines[cursor..edit.base_start.max(cursor)]);
        out.extend_from_slice(&edit.replacement);
        cursor = edit.base_end;
    }
    out.extend_from_slice(&base_lines[cursor.min(end)..end]);
    out
}

fn extract_edits<'a>(base: &[u8], target: &[u8], target_lines: &[&'a [u8]]) -> Vec<EditSpan<'a>> {
    let mut edits: Vec<EditSpan<'a>> = Vec::new();
    let mut cursor = 0usize;
    let mut open = false;
    for op in histogram_diff_lines(base, target) {
        let (start, end, replacement): (usize, usize, &[&'a [u8]]) = match op {
            DiffOp::Equal { old_start, len, .. } => {
                cursor = old_start + len;
                open = false;
                continue;
            }
            DiffOp::Delete { old_start, len } => (old_start, old_start + len, &[]),
            DiffOp::Insert { new_start, len } => {
                (cursor, cursor, &target_lines[new_start..new_start + len])
            }
        };
        cursor = end;
        match edits.last_mut() {
            Some(last) if open => {
                last.base_end = last.base_end.max(end);
                last.replacement.extend_from_slice(replacement);
            }
            _ => edits.push(EditSpan {
                base_start: start,
                base_end: end,
                replacement: replacement.to_vec(),
            }),
        }
        open = true;
    }
    edits
}

fn combine_rust_items<'a>(ours: &[&'a [u8]], theirs: &[&'a [u8]]) -> Option<Vec<&'a [u8]>> {
    let ours_items = split_rust_items(ours)?;
    let mut combined: Vec<&'a [u8]> = ours.to_vec();
    let known: BTreeMap<&str, &Vec<&'a [u8]>> = ours_items
        .iter()
        .map(|(name, lines)| (*name, lines))
        .collect();
    for (name, lines) in split_rust_items(theirs)? {
        match known.get(name) {
            Some(existing) if **existing == lines => {}
            Some(_) => return None,
            None => combined.extend(lines),
        }
    }
    Some(combined)
}

type RustItem<'a> = (&'a str, Vec<&'a [u8]>);

fn split_rust_items<'a>(lines: &[&'a [u8]]) -> Option<Vec<RustItem<'a>>> {
    const SINGLE_LINE: [&str; 6] = [
        "pub mod ",
        "mod ",
        "pub(crate) mod ",
        "pub use ",
        "use ",
        "pub(crate) use ",
    ];
    const BLOCKS: [&str; 8] = [
        "pub fn ",
        "pub async fn ",
        "fn ",
        "async fn ",
        "pub struct ",
        "struct ",
        "pub enum ",
        "enum ",
    ];
    let mut items: Vec<RustItem<'a>> = Vec::new();
    let mut depth = 0i64;
    for &raw in lines {
        let text = std::str::from_utf8(line_text(raw)).ok()?;
        let trimmed = text.trim();
        if depth > 0 {
            items.last_mut()?.1.push(raw);
        } else if trimmed.is_empty() {
            continue;
        } else if SINGLE_LINE.iter().any(|p| trimmed.starts_with(p)) && trimmed.ends_with(';') {
            items.push((trimmed, vec![raw]));
            continue;
        } else {
            let prefix = BLOCKS.iter().find(|p| trimmed.starts_with(**p))?;
            let rest = &trimmed[prefix.len()..];
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(rest.len());
            if end == 0 || !trimmed.contains('{') {
                return None;
            }
            items.push((&rest[..end], vec![raw]));
        }
        depth += trimmed.matches('{').count() as i64 - trimmed.matches('}').count() as i64;
        if depth < 0 {
            return None;
        }
    }
    let mut names: Vec<&str> = items.iter().map(|(n, _)| *n).collect();
    names.sort_unstable();
    names.dedup();
    (depth == 0 && !items.is_empty() && names.len() == items.len()).then_some(items)
}
