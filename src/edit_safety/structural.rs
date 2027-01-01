use crate::domain::SymbolRecord;

/// The exact byte plan used by both MCP replacement and embedded replacement.
pub(crate) struct PreparedReplace {
    pub new_content: Vec<u8>,
    pub old_bytes: usize,
    pub inserted_bytes: usize,
}

pub(crate) fn prepare_replace(
    file_content: &[u8],
    symbol: &SymbolRecord,
    new_body: &str,
    member: Option<ListMember>,
) -> Result<PreparedReplace, &'static str> {
    let (start, end) = symbol.byte_range;
    let (splice_start, _) = replacement_splice_range(file_content, symbol, new_body, member)?;
    let indent = detect_indentation(file_content, start);
    let line_ending = detect_line_ending(file_content);
    let normalized = normalize_line_endings(new_body.as_bytes(), line_ending);
    let normalized_str = std::str::from_utf8(&normalized).unwrap_or(new_body);
    let mut indented = if member.is_some() {
        normalized
    } else {
        indent_replacement(file_content, symbol, normalized_str, &indent, line_ending)
    };
    let mid_line = file_content[..splice_start as usize]
        .iter()
        .rev()
        .take_while(|&&byte| byte != b'\n')
        .any(|byte| !byte.is_ascii_whitespace());
    if mid_line && member.is_none() {
        indented = indented.trim_ascii_start().to_vec();
    }
    let new_content = apply_splice(file_content, (splice_start, end), &indented);
    Ok(PreparedReplace {
        new_content,
        old_bytes: (end - start) as usize,
        inserted_bytes: indented.len(),
    })
}

/// The physical source bytes consumed by `prepare_replace`, including any
/// leading modifiers, indentation, or attached docs it actually removes.
pub(crate) fn replacement_splice_range(
    file_content: &[u8],
    symbol: &SymbolRecord,
    new_body: &str,
    member: Option<ListMember>,
) -> Result<(u32, u32), &'static str> {
    let (start, end) = symbol.byte_range;
    if start > end || end as usize > file_content.len() || symbol.effective_start() > start {
        return Err("symbol span is outside the captured file");
    }
    if member.is_some() {
        let start = if body_starts_with_doc_comment(new_body) {
            symbol.effective_start()
        } else {
            start
        };
        return Ok((start, end));
    }
    let new_body_supplies_docs = body_starts_with_doc_comment(new_body);
    let effective = if new_body_supplies_docs {
        symbol.effective_start() as usize
    } else {
        start as usize
    };
    let raw_line_start = file_content[..effective]
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map(|position| position + 1)
        .unwrap_or(0);
    let floor = removal_floor(file_content, raw_line_start, effective);
    let splice_start = if floor > raw_line_start {
        effective - file_content[floor..effective].trim_ascii_start().len()
    } else if new_body_supplies_docs {
        raw_line_start
    } else {
        docless_replacement_splice_start(file_content, raw_line_start, start as usize)
    };
    Ok((splice_start as u32, end))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SyntaxCheck {
    Passed,
    Regressed(String),
    NotRun(&'static str),
}

impl SyntaxCheck {
    pub(crate) fn reply_line(&self) -> String {
        match self {
            Self::Passed => "Syntax check: passed".to_string(),
            Self::NotRun(reason) => format!("Syntax check: not run ({reason})"),
            Self::Regressed(_) => "Syntax check: failed".to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SyntaxEdit<'a> {
    Text,
    Delete(&'a str),
}

pub(crate) struct SourceTree<'a> {
    content: &'a [u8],
    language: &'a crate::domain::LanguageId,
    path: &'a str,
    tree: std::sync::OnceLock<Result<tree_sitter::Tree, &'static str>>,
}

impl<'a> SourceTree<'a> {
    pub(crate) fn new(
        content: &'a [u8],
        language: &'a crate::domain::LanguageId,
        path: &'a str,
    ) -> Self {
        Self {
            content,
            language,
            path,
            tree: std::sync::OnceLock::new(),
        }
    }

    fn tsx(&self) -> bool {
        crate::domain::LanguageId::is_tsx_path(self.path)
    }

    fn tree(&self) -> Result<&tree_sitter::Tree, &'static str> {
        self.tree
            .get_or_init(|| {
                if !crate::parsing::has_source_grammar(self.language, self.tsx()) {
                    return Err("no bundled parser for this language");
                }
                let source =
                    std::str::from_utf8(self.content).map_err(|_| "the file is not UTF-8")?;
                crate::parsing::parse_source_tree(source, self.language, self.tsx())
                    .map_err(|_| "the parser did not finish")
            })
            .as_ref()
            .map_err(|reason| *reason)
    }
}

fn byte_point(bytes: &[u8], at: usize) -> tree_sitter::Point {
    let head = &bytes[..at];
    let row = head.iter().filter(|&&byte| byte == b'\n').count();
    let column = at
        - head
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |line| line + 1);
    tree_sitter::Point::new(row, column)
}

fn splice_edit(before: &[u8], after: &[u8]) -> tree_sitter::InputEdit {
    let prefix = before.iter().zip(after).take_while(|(a, b)| a == b).count();
    let room = before.len().min(after.len()) - prefix;
    let suffix = before
        .iter()
        .rev()
        .zip(after.iter().rev())
        .take(room)
        .take_while(|(a, b)| a == b)
        .count();
    let (old_end, new_end) = (before.len() - suffix, after.len() - suffix);
    tree_sitter::InputEdit {
        start_byte: prefix,
        old_end_byte: old_end,
        new_end_byte: new_end,
        start_position: byte_point(before, prefix),
        old_end_position: byte_point(before, old_end),
        new_end_position: byte_point(after, new_end),
    }
}

pub(crate) fn syntax_check(
    before: &SourceTree<'_>,
    after: &[u8],
    edit: SyntaxEdit<'_>,
) -> SyntaxCheck {
    let tree = match before.tree() {
        Ok(tree) => tree,
        Err(reason) => return SyntaxCheck::NotRun(reason),
    };
    if tree.root_node().has_error() {
        return SyntaxCheck::NotRun("the file already had syntax errors");
    }
    let Ok(source) = std::str::from_utf8(after) else {
        return SyntaxCheck::NotRun("the file is not UTF-8");
    };
    let mut edited = tree.clone();
    edited.edit(&splice_edit(before.content, after));
    let tree =
        match crate::parsing::reparse_source_tree(source, before.language, before.tsx(), &edited) {
            Ok(tree) => tree,
            Err(_) => return SyntaxCheck::NotRun("the parser did not finish"),
        };
    if !tree.root_node().has_error() {
        return SyntaxCheck::Passed;
    }
    let (language, path) = (before.language, before.path);
    let line = first_syntax_error(tree.root_node()).map_or(0, |node| node.start_position().row);
    let snippet = after
        .split(|&byte| byte == b'\n')
        .nth(line)
        .map(|text| {
            String::from_utf8_lossy(text)
                .trim()
                .chars()
                .take(60)
                .collect::<String>()
        })
        .unwrap_or_default();
    let observed = format!(
        "the bundled {} parser reports a syntax error at line {} (`{snippet}`)",
        language.name(),
        line + 1
    );
    SyntaxCheck::Regressed(match edit {
        SyntaxEdit::Text => format!(
            "Error: {observed} after this edit and none before; nothing was written. Fix the new text and retry; if the text is valid syntax this parser does not know yet, apply it with a plain text edit, after which SymForge re-indexes the file."
        ),
        SyntaxEdit::Delete(name) => format!(
            "Error: {observed} after deleting `{name}` and none before: the span SymForge computed for this deletion would break `{path}`; nothing was written. Delete it with a plain text edit instead, after which SymForge re-indexes the file."
        ),
    })
}

fn first_syntax_error(root: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if node.is_error() || node.is_missing() {
            return Some(node);
        }
        if node.has_error() && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return None;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ListMember {
    delete: (u32, u32),
}

pub(crate) fn list_member(source: &SourceTree<'_>, symbol: &SymbolRecord) -> Option<ListMember> {
    if matches!(
        source.language,
        crate::domain::LanguageId::JavaScript | crate::domain::LanguageId::TypeScript
    ) {
        return declarator_member(source.tree().ok()?, source.content, symbol);
    }
    inline_list_member(source.content, symbol).then(|| ListMember {
        delete: inline_member_delete_range(source.content, symbol),
    })
}

fn declarator_member(
    tree: &tree_sitter::Tree,
    file_content: &[u8],
    symbol: &SymbolRecord,
) -> Option<ListMember> {
    let (start, end) = (symbol.byte_range.0 as usize, symbol.byte_range.1 as usize);
    let declarator = std::iter::successors(
        tree.root_node().descendant_for_byte_range(start, end),
        |node| node.parent(),
    )
    .take_while(|node| node.start_byte() == start && node.end_byte() == end)
    .find(|node| node.kind() == "variable_declarator")?;
    let declaration = declarator.parent()?;
    let children: Vec<_> = declaration.children(&mut declaration.walk()).collect();
    if children
        .iter()
        .filter(|n| n.kind() == "variable_declarator")
        .count()
        < 2
    {
        return None;
    }
    let at = children.iter().position(|n| *n == declarator)?;
    let next_comma = children[at..].iter().find(|n| n.kind() == ",");
    let delete = match next_comma {
        Some(comma) => {
            let tail = &file_content[comma.end_byte()..];
            let skip = tail.iter().take_while(|b| b.is_ascii_whitespace()).count();
            (symbol.effective_start(), (comma.end_byte() + skip) as u32)
        }
        None => {
            let comma = children[..at].iter().rev().find(|n| n.kind() == ",")?;
            let head = &file_content[..comma.start_byte()];
            let skip = head
                .iter()
                .rev()
                .take_while(|b| b.is_ascii_whitespace())
                .count();
            ((comma.start_byte() - skip) as u32, end as u32)
        }
    };
    Some(ListMember { delete })
}
pub(crate) fn inline_list_member(file_content: &[u8], symbol: &SymbolRecord) -> bool {
    let (start, end) = (
        symbol.effective_start() as usize,
        symbol.byte_range.1 as usize,
    );
    if start > end || end > file_content.len() {
        return false;
    }
    let line_start = file_content[..start]
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |position| position + 1);
    let before = file_content[line_start..start].trim_ascii_end();
    let after = file_content[end..]
        .iter()
        .find(|byte| !matches!(byte, b' ' | b'\t'));
    !before.is_empty() && (before.ends_with(b",") || after == Some(&b','))
}

pub(crate) fn refuse_list_member(
    member: Option<ListMember>,
    symbol: &SymbolRecord,
) -> Result<(), String> {
    if member.is_some() {
        return Err(format!(
            "Cannot insert next to `{}`: it shares one declaration with its siblings; insert relative to a whole statement instead",
            symbol.name
        ));
    }
    Ok(())
}
// ---------------------------------------------------------------------------
// Core splice
// ---------------------------------------------------------------------------

/// Splice `replacement` bytes into `content` at the given byte range [start, end).
pub(crate) fn apply_splice(content: &[u8], range: (u32, u32), replacement: &[u8]) -> Vec<u8> {
    let start = (range.0 as usize).min(content.len());
    let end = (range.1 as usize).clamp(start, content.len());
    let mut result = Vec::with_capacity(content.len() - (end - start) + replacement.len());
    result.extend_from_slice(&content[..start]);
    result.extend_from_slice(replacement);
    result.extend_from_slice(&content[end..]);
    result
}

// ---------------------------------------------------------------------------
// Line ending detection and normalization
// ---------------------------------------------------------------------------

/// Detected line ending style of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineEnding {
    Lf,
    CrLf,
}

impl LineEnding {
    /// Returns the byte sequence for this line ending.
    pub(crate) fn as_bytes(&self) -> &[u8] {
        match self {
            LineEnding::Lf => b"\n",
            LineEnding::CrLf => b"\r\n",
        }
    }
}

/// Detect the dominant line ending style in file content.
/// Counts \r\n pairs vs lone \n. If \r\n > lone \n → CrLf, else Lf.
/// Empty or no-newline content defaults to Lf.
pub(crate) fn detect_line_ending(content: &[u8]) -> LineEnding {
    let mut crlf_count: usize = 0;
    let mut lf_count: usize = 0;
    let mut i = 0;
    while i < content.len() {
        if i + 1 < content.len() && content[i] == b'\r' && content[i + 1] == b'\n' {
            crlf_count += 1;
            i += 2;
        } else if content[i] == b'\n' {
            lf_count += 1;
            i += 1;
        } else {
            i += 1;
        }
    }
    if crlf_count > lf_count {
        LineEnding::CrLf
    } else {
        LineEnding::Lf
    }
}

/// Normalize line endings in generated/replacement text to match the target style.
/// 1. Convert \r\n → \n  2. Convert lone \r → \n  3. If target is CrLf, convert \n → \r\n
pub(crate) fn normalize_line_endings(text: &[u8], target: LineEnding) -> Vec<u8> {
    // Step 1+2: canonicalize to \n
    let mut canonical = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if i + 1 < text.len() && text[i] == b'\r' && text[i + 1] == b'\n' {
            canonical.push(b'\n');
            i += 2;
        } else if text[i] == b'\r' {
            canonical.push(b'\n');
            i += 1;
        } else {
            canonical.push(text[i]);
            i += 1;
        }
    }
    match target {
        LineEnding::Lf => canonical,
        LineEnding::CrLf => {
            let mut result = Vec::with_capacity(canonical.len() * 2);
            for &byte in &canonical {
                if byte == b'\n' {
                    result.extend_from_slice(b"\r\n");
                } else {
                    result.push(byte);
                }
            }
            result
        }
    }
}

// ---------------------------------------------------------------------------
// Indentation utilities
// ---------------------------------------------------------------------------

/// Detect the leading whitespace on the line containing `byte_offset`.
pub(crate) fn detect_indentation(content: &[u8], byte_offset: u32) -> Vec<u8> {
    let offset = byte_offset as usize;
    let line_start = content[..offset]
        .iter()
        .rposition(|&b| b == b'\n')
        .map(|p| p + 1)
        .unwrap_or(0);
    let indent_end = content[line_start..]
        .iter()
        .position(|b| !b.is_ascii_whitespace() || *b == b'\n')
        .unwrap_or(0);
    content[line_start..line_start + indent_end].to_vec()
}

/// The longest leading-whitespace prefix common to every line of `lines` that
/// has non-whitespace content (blank / whitespace-only lines are ignored). This
/// is the body's uniform base indent — empty when any content line is already
/// flush-left (the normal case). Mirrors the prefix `textwrap.dedent` strips.
fn common_leading_whitespace<'a>(lines: &[&'a str]) -> &'a str {
    let mut common: Option<&'a str> = None;
    for raw in lines {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.trim().is_empty() {
            continue;
        }
        let ws = &line[..line.len() - line.trim_start().len()];
        common = Some(match common {
            None => ws,
            Some(prev) => {
                let max = prev.len().min(ws.len());
                let (pb, wb) = (prev.as_bytes(), ws.as_bytes());
                let mut end = 0;
                while end < max && pb[end] == wb[end] {
                    end += 1;
                }
                &prev[..end]
            }
        });
        if common == Some("") {
            break;
        }
    }
    common.unwrap_or("")
}

pub(crate) fn indent_replacement(
    file_content: &[u8],
    symbol: &SymbolRecord,
    body: &str,
    indent: &[u8],
    line_ending: LineEnding,
) -> Vec<u8> {
    if !carries_file_indentation(file_content, symbol, body, indent) {
        return apply_indentation(body, indent, line_ending);
    }
    let mut indented = indent.to_vec();
    indented.extend_from_slice(&normalize_line_endings(body.as_bytes(), line_ending));
    indented
}

fn leads_with_marker(line: &[u8]) -> bool {
    let line = line.trim_ascii_start();
    [&b"@"[..], b"///", b"//!", b"/*", b"*", b"#["]
        .iter()
        .any(|marker| line.starts_with(marker))
}

fn nonblank_lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    text.split(|&byte| byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .filter(|line| !line.trim_ascii().is_empty())
}

fn leading_width(line: &[u8]) -> usize {
    line.len() - line.trim_ascii_start().len()
}

fn carries_file_indentation(
    file_content: &[u8],
    symbol: &SymbolRecord,
    body: &str,
    indent: &[u8],
) -> bool {
    let mut body_lines = nonblank_lines(body.as_bytes());
    let Some(first) = body_lines.next() else {
        return false;
    };
    let rest: Vec<&[u8]> = body_lines.collect();
    let Some(second) = rest.first() else {
        return false;
    };
    if indent.is_empty()
        || leading_width(first) != 0
        || !rest.iter().all(|line| line.starts_with(indent))
    {
        return false;
    }
    let brings_marker = leads_with_marker(first);
    let start = if brings_marker {
        symbol.effective_start()
    } else {
        symbol.byte_range.0
    } as usize;
    let end = symbol.byte_range.1 as usize;
    let Some(current) = file_content.get(start..end) else {
        return false;
    };
    let line_start = file_content[..start]
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |position| position + 1);
    let lead = &file_content[line_start..start];
    if !lead.trim_ascii().is_empty() {
        return false;
    }
    let mut current_lines: Vec<(usize, &[u8])> = Vec::new();
    for (index, line) in nonblank_lines(current).enumerate() {
        let width = if index == 0 {
            lead.len()
        } else {
            leading_width(line)
        };
        current_lines.push((width, line));
    }
    if !brings_marker {
        let skip = current_lines
            .iter()
            .take_while(|(_, line)| leads_with_marker(line))
            .count();
        current_lines.drain(..skip);
    }
    match current_lines.as_slice() {
        [(first_width, _), (second_width, _), ..] => {
            *first_width > 0 && leading_width(second) == *second_width
        }
        _ => false,
    }
}

/// Re-column `text` to `indent`: strip the body's uniform base indent, then
/// prefix each non-empty line with `indent`, using the given line ending.
///
/// Stripping the common base indent first means a body the caller pasted at
/// some other column (e.g. an 8-space chat-context indent) is re-columned to
/// exactly the symbol's `indent` rather than COMPOUNDING to base+indent. When
/// the body is already flush-left (its first content line has no leading
/// whitespace — the normal case) the base is empty and this is a pure prefix,
/// so existing callers are unaffected.
pub(crate) fn apply_indentation(text: &str, indent: &[u8], line_ending: LineEnding) -> Vec<u8> {
    let mut result = Vec::new();
    // Use split('\n') instead of lines() so that trailing newlines produce a trailing
    // empty element, preserving them. str::lines() silently strips all trailing newlines.
    let parts: Vec<&str> = text.split('\n').collect();
    let base = common_leading_whitespace(&parts);
    for (i, line) in parts.iter().enumerate() {
        // Strip '\r' left behind by split('\n') on CRLF input; re-emit via line_ending.
        let line = line.strip_suffix('\r').unwrap_or(line);
        if i > 0 {
            result.extend_from_slice(line_ending.as_bytes());
        }
        if !line.is_empty() {
            // Dedent the uniform base, then apply the symbol's column.
            let dedented = line.strip_prefix(base).unwrap_or(line);
            result.extend_from_slice(indent);
            result.extend_from_slice(dedented.as_bytes());
        }
    }
    result
}

// ---------------------------------------------------------------------------
// Insert helpers
// ---------------------------------------------------------------------------

/// Build an insertion using a boundary verified against the current source bytes.
pub(crate) fn build_insert_before(
    file_content: &[u8],
    sym: &SymbolRecord,
    new_code: &str,
    line_ending: LineEnding,
    language: &crate::domain::LanguageId,
) -> Result<Vec<u8>, String> {
    let position = insert_before_position(file_content, sym, language)?;
    Ok(build_insert_before_at_position(
        file_content,
        sym,
        new_code,
        line_ending,
        position,
        &detect_indentation(file_content, sym.byte_range.0),
    ))
}

pub(crate) fn build_insert_before_at_position(
    file_content: &[u8],
    sym: &SymbolRecord,
    new_code: &str,
    line_ending: LineEnding,
    line_start: u32,
    indent: &[u8],
) -> Vec<u8> {
    let normalized = normalize_line_endings(new_code.as_bytes(), line_ending);
    let normalized_str = std::str::from_utf8(&normalized).unwrap_or(new_code);
    let indented = apply_indentation(normalized_str, indent, line_ending);
    let mut insertion = indented;
    let le = line_ending.as_bytes();
    let separator: Vec<u8> = if sym.doc_byte_range.is_some() {
        le.to_vec()
    } else {
        // Use single newline only when a blank line already precedes the symbol
        // (avoids creating triple-newline sequences). At start-of-file (empty prefix),
        // there's no existing blank line, so use double newline for visual separation.
        let prefix = &file_content[..line_start as usize];
        let already_has_blank = match line_ending {
            LineEnding::CrLf => {
                prefix.len() >= 4
                    && prefix[prefix.len() - 2] == b'\r'
                    && prefix[prefix.len() - 1] == b'\n'
                    && prefix[prefix.len() - 4] == b'\r'
                    && prefix[prefix.len() - 3] == b'\n'
            }
            LineEnding::Lf => {
                prefix.len() >= 2
                    && prefix[prefix.len() - 1] == b'\n'
                    && prefix[prefix.len() - 2] == b'\n'
            }
        };
        if already_has_blank {
            le.to_vec()
        } else {
            let mut sep = Vec::with_capacity(le.len() * 2);
            sep.extend_from_slice(le);
            sep.extend_from_slice(le);
            sep
        }
    };
    insertion.extend_from_slice(&separator);
    apply_splice(file_content, (line_start, line_start), &insertion)
}

pub(crate) fn insert_before_position(
    file_content: &[u8],
    sym: &SymbolRecord,
    language: &crate::domain::LanguageId,
) -> Result<u32, String> {
    let sym_start = if *language == crate::domain::LanguageId::Rust {
        let source = std::str::from_utf8(file_content).map_err(|_| {
            "Cannot determine Rust insertion boundary: source is not UTF-8".to_string()
        })?;
        crate::parsing::languages::rust_insertion_prefix_start(source, sym)?
    } else {
        sym.effective_start()
    } as usize;
    let prefix = file_content
        .get(..sym_start)
        .ok_or_else(|| "Cannot determine insertion boundary: span is out of bounds".to_string())?;
    let line_start = prefix
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |position| position + 1);
    if *language == crate::domain::LanguageId::Rust
        && !prefix[line_start..].iter().all(u8::is_ascii_whitespace)
    {
        return Err(
            "Cannot insert before a Rust item sharing its line with preceding code".to_string(),
        );
    }
    let lead = &prefix[line_start..];
    let closes = lead.windows(2).position(|pair| pair == b"*/");
    let opens = lead.windows(2).position(|pair| pair == b"/*");
    if closes.is_some_and(|close| opens.is_none_or(|open| close < open)) {
        return Err("Cannot insert before a symbol whose line ends a comment".to_string());
    }
    Ok(line_start as u32)
}

/// Build the bytes to insert after a symbol: existing content + blank line + indented content.
///
/// Handles the C/C++ quirk where struct/enum/class definitions end their tree-sitter
/// node at `}` while the actual declaration includes a trailing `;`.  When the byte
/// immediately following the symbol end (skipping spaces/tabs) is `;`, the insertion
/// point moves past it so the result stays syntactically valid.
pub(crate) fn build_insert_after(
    file_content: &[u8],
    sym: &SymbolRecord,
    new_code: &str,
    line_ending: LineEnding,
) -> Vec<u8> {
    let indent = detect_indentation(file_content, sym.byte_range.0);
    let normalized = normalize_line_endings(new_code.as_bytes(), line_ending);
    let normalized_str = std::str::from_utf8(&normalized).unwrap_or(new_code);
    let indented = apply_indentation(normalized_str, &indent, line_ending);
    let le = line_ending.as_bytes();
    let mut insertion = Vec::new();
    insertion.extend_from_slice(le);
    insertion.extend_from_slice(le);
    insertion.extend_from_slice(&indented);
    // Skip past a trailing `;` that belongs to the parent declaration (C/C++
    // struct/enum/class: tree-sitter node ends at `}`, declaration at `};`).
    let insert_pos = insert_after_position(file_content, sym);
    apply_splice(file_content, (insert_pos, insert_pos), &insertion)
}

pub(crate) fn insert_after_position(file_content: &[u8], sym: &SymbolRecord) -> u32 {
    skip_trailing_semicolon(file_content, sym.byte_range.1 as usize) as u32
}

/// If the byte(s) immediately after `pos` (skipping spaces and tabs, but not
/// newlines) form a `;`, return the position just past it.  Otherwise return `pos`.
fn skip_trailing_semicolon(content: &[u8], pos: usize) -> usize {
    let mut i = pos;
    while i < content.len() && (content[i] == b' ' || content[i] == b'\t') {
        i += 1;
    }
    if i < content.len() && content[i] == b';' {
        i + 1
    } else {
        pos
    }
}

// ---------------------------------------------------------------------------
// Delete helper
// ---------------------------------------------------------------------------

/// Walk upward from `line_start` (the first byte of the symbol's opening
/// line) and include contiguous Rust outer-attribute lines (`#[...]`) that sit
/// directly above the item with no blank line between. Attributes belong to
/// the item; leaving them behind on a delete orphans them onto the following
/// item — for example a stray `#[test]` that then fails to compile. Inner
/// attributes (`#![...]`) are not consumed (they belong to the enclosing
/// scope), and only the leading line of a multi-line attribute is recognized,
/// which is never worse than the previous behaviour of consuming none.
fn extend_past_leading_attributes(file_content: &[u8], line_start: usize) -> usize {
    let mut start = line_start;
    while start > 0 {
        // `start` sits just past a '\n'; find the bounds of the line above it.
        let prev_line_end = start - 1;
        let prev_line_start = file_content[..prev_line_end]
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|p| p + 1)
            .unwrap_or(0);
        let line = &file_content[prev_line_start..prev_line_end];
        if is_attribute_line(line) {
            start = prev_line_start;
        } else {
            break;
        }
    }
    start
}

fn is_attribute_line(line: &[u8]) -> bool {
    let mut rest = line.trim_ascii();
    if !rest.starts_with(b"#[") {
        return false;
    }
    while rest.starts_with(b"#[") {
        let mut depth = 0usize;
        let close = rest.iter().position(|&byte| {
            match byte {
                b'[' => depth += 1,
                b']' => depth = depth.saturating_sub(1),
                _ => return false,
            }
            depth == 0
        });
        let Some(close) = close else {
            return false;
        };
        rest = rest[close + 1..].trim_ascii_start();
    }
    only_trivia(rest)
}

/// Whether `rest` of a line holds nothing but complete comments.
fn only_trivia(rest: &[u8]) -> bool {
    let mut rest = rest.trim_ascii();
    while let Some(body) = rest.strip_prefix(b"/*".as_slice()) {
        let Some(close) = body.windows(2).position(|pair| pair == b"*/") else {
            return false;
        };
        rest = body[close + 2..].trim_ascii_start();
    }
    rest.is_empty()
        || rest.starts_with(b"//")
        || (rest.starts_with(b"#") && !rest.starts_with(b"#[") && !rest.starts_with(b"#!["))
}

/// First byte of `boundary`'s line that an edit may remove: past any comment
/// closing there and any neighbouring code.
fn removal_floor(file_content: &[u8], line_start: usize, boundary: usize) -> usize {
    let prefix = &file_content[line_start..boundary];
    let comment = prefix
        .windows(2)
        .rposition(|pair| pair == b"*/")
        .map(|position| position + 2);
    let mut parens = 0i32;
    let mut neighbor = None;
    for (position, pair) in prefix.windows(2).enumerate() {
        match pair[0] {
            b'(' => parens += 1,
            b')' => parens -= 1,
            b'{' | b'}' | b';' if parens == 0 && pair[1].is_ascii_whitespace() => {
                neighbor = Some(position + 1);
            }
            _ => {}
        }
    }
    line_start + comment.max(neighbor).unwrap_or(0)
}

/// Whether `body` begins (first non-blank line) with a doc-comment marker.
///
/// Used by `replace_symbol_body` to decide whether the caller intends to
/// supply fresh docs for the symbol. When true, the splice range extends
/// past the existing docs so the old ones are replaced. When false, the
/// splice starts at the signature line so attached docs are preserved.
///
/// Conservative on purpose: only matches markers that are unambiguously
/// doc comments across the grammars SymForge indexes. Line comments like
/// `//` and `#` are NOT counted because they may be ordinary code
/// comments or, for `#`, Rust attributes (e.g., `#[inline]`).
pub(crate) fn body_starts_with_doc_comment(body: &str) -> bool {
    let Some(first) = body.lines().find(|l| !l.trim().is_empty()) else {
        return false;
    };
    let trimmed = first.trim_start();
    trimmed.starts_with("///")
        || trimmed.starts_with("//!")
        || trimmed.starts_with("/**")
        || trimmed.starts_with("/*!")
        || trimmed.starts_with("#[doc")
}

/// Return the splice start for a docless replacement.
///
/// Normally this is the start of the symbol's source line. When a doc marker
/// shares the line with the symbol, preserve the marker and its separator, then
/// replace the old modifiers/signature with the caller's `new_body`.
pub(crate) fn docless_replacement_splice_start(
    file_content: &[u8],
    raw_line_start: usize,
    symbol_start: usize,
) -> usize {
    if raw_line_start >= symbol_start || symbol_start > file_content.len() {
        return raw_line_start;
    }

    let prefix = &file_content[raw_line_start..symbol_start];
    same_line_doc_prefix_end(prefix)
        .map(|end| raw_line_start + end)
        .unwrap_or(raw_line_start)
}

fn same_line_doc_prefix_end(prefix: &[u8]) -> Option<usize> {
    let Ok(text) = std::str::from_utf8(prefix) else {
        return None;
    };
    let leading = text.len() - text.trim_start().len();
    let trimmed = &text[leading..];

    if trimmed.starts_with("/**") || trimmed.starts_with("/*!") {
        let marker_end = trimmed.find("*/")? + 2;
        let after_padding = trimmed[marker_end..]
            .find(|c: char| !c.is_whitespace())
            .map(|pos| marker_end + pos)
            .unwrap_or(trimmed.len());
        return Some(leading + after_padding);
    }

    if trimmed.starts_with("#[doc") {
        let marker_end = trimmed.find(']')? + 1;
        let after_padding = trimmed[marker_end..]
            .find(|c: char| !c.is_whitespace())
            .map(|pos| marker_end + pos)
            .unwrap_or(trimmed.len());
        return Some(leading + after_padding);
    }

    None
}

pub(crate) fn build_delete(
    file_content: &[u8],
    sym: &SymbolRecord,
    line_ending: LineEnding,
    member: Option<ListMember>,
) -> Vec<u8> {
    let (start, end) = delete_source_range(file_content, sym, line_ending, member);
    let spliced = apply_splice(file_content, (start, end), b"");
    collapse_blank_lines(&spliced, line_ending)
}

pub(crate) fn delete_source_range(
    file_content: &[u8],
    sym: &SymbolRecord,
    line_ending: LineEnding,
    member: Option<ListMember>,
) -> (u32, u32) {
    if let Some(member) = member {
        return member.delete;
    }
    // Extend to start of line (include leading whitespace and attached attributes),
    // but never into a comment or a neighbouring symbol.
    let doc_start = sym.effective_start() as usize;
    let line_start = file_content[..doc_start]
        .iter()
        .rposition(|&b| b == b'\n')
        .map(|p| p + 1)
        .unwrap_or(0);
    let floor = removal_floor(file_content, line_start, doc_start);
    let clamped = floor > line_start;
    let start = if clamped {
        floor
    } else {
        extend_past_leading_attributes(file_content, line_start)
    } as u32;

    let symbol_end = sym.byte_range.1 as usize;
    let line_end = file_content[symbol_end..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(file_content.len(), |p| symbol_end + p);
    let tail = &file_content[symbol_end..line_end];
    let separators = tail
        .iter()
        .take_while(|&&b| matches!(b, b';' | b',' | b' ' | b'\t' | b'\r'))
        .count();
    if clamped || !only_trivia(&tail[separators..]) {
        let kept = tail[..separators]
            .iter()
            .rposition(|&b| matches!(b, b';' | b','))
            .map_or(0, |p| p + 1);
        return (start, (symbol_end + kept) as u32);
    }

    // Consume the line ending and one more blank line (CRLF-aware).
    let mut pos = (line_end + 1).min(file_content.len());
    let blank: &[u8] = line_ending.as_bytes();
    if file_content[pos..].starts_with(blank) {
        pos += blank.len();
    }
    (start, pos as u32)
}

fn inline_member_delete_range(file_content: &[u8], sym: &SymbolRecord) -> (u32, u32) {
    let (start, end) = (sym.byte_range.0 as usize, sym.byte_range.1 as usize);
    let blank = |byte: &u8| matches!(byte, b' ' | b'\t');
    let after = end + file_content[end..].iter().take_while(|b| blank(b)).count();
    if file_content.get(after) == Some(&b',') {
        let next = after
            + 1
            + file_content[after + 1..]
                .iter()
                .take_while(|b| blank(b))
                .count();
        return (start as u32, next as u32);
    }
    let before = start
        - file_content[..start]
            .iter()
            .rev()
            .take_while(|b| blank(b))
            .count();
    let comma = before.saturating_sub(1);
    (comma as u32, end as u32)
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SpliceFootprint {
    Bytes(u32, u32),
    Insert(u32),
}

pub(crate) fn splice_footprints_overlap(left: SpliceFootprint, right: SpliceFootprint) -> bool {
    match (left, right) {
        (SpliceFootprint::Bytes(a, b), SpliceFootprint::Bytes(c, d)) => a < d && c < b,
        (SpliceFootprint::Insert(at), SpliceFootprint::Bytes(start, end))
        | (SpliceFootprint::Bytes(start, end), SpliceFootprint::Insert(at)) => {
            start <= at && at < end
        }
        (SpliceFootprint::Insert(left), SpliceFootprint::Insert(right)) => left == right,
    }
}

/// Extra source ranges removed by `build_delete`'s whole-file blank-line
/// cleanup, expressed in the same original byte coordinates as the main
/// deletion. A batch must account for these before applying cached spans.
pub(crate) fn delete_cleanup_ranges(
    file_content: &[u8],
    sym: &SymbolRecord,
    line_ending: LineEnding,
    member: Option<ListMember>,
) -> Vec<(u32, u32)> {
    let (start, end) = delete_source_range(file_content, sym, line_ending, member);
    let spliced = apply_splice(file_content, (start, end), b"");
    let mut removed = Vec::new();
    match line_ending {
        LineEnding::Lf => {
            let mut consecutive = 0;
            for (position, byte) in spliced.iter().enumerate() {
                if *byte == b'\n' {
                    consecutive += 1;
                    if consecutive > 2 {
                        push_cleanup_range(&mut removed, position, position + 1, start, end);
                    }
                } else {
                    consecutive = 0;
                }
            }
        }
        LineEnding::CrLf => {
            let mut consecutive = 0;
            let mut position = 0;
            while position < spliced.len() {
                if spliced.get(position..position + 2) == Some(b"\r\n") {
                    consecutive += 1;
                    if consecutive > 2 {
                        push_cleanup_range(&mut removed, position, position + 2, start, end);
                    }
                    position += 2;
                } else {
                    consecutive = 0;
                    position += 1;
                }
            }
        }
    }
    removed
}

fn push_cleanup_range(
    removed: &mut Vec<(u32, u32)>,
    spliced_start: usize,
    spliced_end: usize,
    main_start: u32,
    main_end: u32,
) {
    let boundary = main_start as usize;
    for (start, end) in [
        (spliced_start, spliced_end.min(boundary)),
        (spliced_start.max(boundary), spliced_end),
    ] {
        if start >= end {
            continue;
        }
        let shift = if start >= boundary {
            (main_end - main_start) as usize
        } else {
            0
        };
        let source_start = (start + shift) as u32;
        let source_end = (end + shift) as u32;
        if let Some(last) = removed.last_mut()
            && last.1 == source_start
        {
            last.1 = source_end;
        } else {
            removed.push((source_start, source_end));
        }
    }
}

/// Any removed byte before an unprocessed splice shifts its captured offset;
/// removal within a splice changes its target bytes. Both require refusal.
pub(crate) fn cleanup_invalidates_splice(cleanup: &[(u32, u32)], other: SpliceFootprint) -> bool {
    let last_target_byte = match other {
        SpliceFootprint::Bytes(_, end) => end,
        SpliceFootprint::Insert(at) => at.saturating_add(1),
    };
    cleanup.iter().any(|(start, _)| *start < last_target_byte)
}

/// Collapse runs of 3+ consecutive newlines down to 2 (one blank line).
/// On CRLF files, counts `\r\n` pairs; on LF files, counts `\n` bytes.
pub(crate) fn collapse_blank_lines(content: &[u8], line_ending: LineEnding) -> Vec<u8> {
    let mut result = Vec::with_capacity(content.len());
    match line_ending {
        LineEnding::Lf => {
            let mut consecutive_newlines = 0u32;
            for &b in content {
                if b == b'\n' {
                    consecutive_newlines += 1;
                    if consecutive_newlines <= 2 {
                        result.push(b);
                    }
                } else {
                    consecutive_newlines = 0;
                    result.push(b);
                }
            }
        }
        LineEnding::CrLf => {
            // Count \r\n pairs as line endings; threshold at 2 pairs (one blank line).
            let mut consecutive_line_endings = 0u32;
            let mut i = 0;
            while i < content.len() {
                if i + 1 < content.len() && content[i] == b'\r' && content[i + 1] == b'\n' {
                    consecutive_line_endings += 1;
                    if consecutive_line_endings <= 2 {
                        result.push(b'\r');
                        result.push(b'\n');
                    }
                    i += 2;
                } else {
                    consecutive_line_endings = 0;
                    result.push(content[i]);
                    i += 1;
                }
            }
        }
    }
    result
}

// ---------------------------------------------------------------------------
// Edit-within helper
// ---------------------------------------------------------------------------

/// Find-and-replace text within a symbol's byte range. Returns (new_content, replacement_count).
pub(crate) fn build_edit_within(
    file_content: &[u8],
    sym: &SymbolRecord,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
) -> Result<(Vec<u8>, usize), String> {
    let sym_start = sym.effective_start() as usize;
    let sym_end = sym.byte_range.1 as usize;
    let body = &file_content[sym_start..sym_end];
    let body_str =
        std::str::from_utf8(body).map_err(|_| "Symbol body is not valid UTF-8.".to_string())?;

    // Callers (LLMs) almost always supply `\n`-separated text regardless of the
    // file's on-disk convention. Normalize both the search needle and the
    // replacement to the file's dominant line ending so matches succeed in
    // CRLF files and the splice never introduces mixed line endings.
    let line_ending = detect_line_ending(file_content);
    let needle = String::from_utf8(normalize_line_endings(old_text.as_bytes(), line_ending))
        .map_err(|_| "Normalized search text is not valid UTF-8.".to_string())?;
    let replacement = String::from_utf8(normalize_line_endings(new_text.as_bytes(), line_ending))
        .map_err(|_| "Normalized replacement text is not valid UTF-8.".to_string())?;

    let (new_body, count) = if replace_all {
        let count = body_str.matches(needle.as_str()).count();
        if count == 0 {
            return Err(format!(
                "`{old_text}` not found within symbol `{}`",
                sym.name
            ));
        }
        (
            body_str.replace(needle.as_str(), replacement.as_str()),
            count,
        )
    } else {
        match body_str.find(needle.as_str()) {
            Some(_) => (
                body_str.replacen(needle.as_str(), replacement.as_str(), 1),
                1,
            ),
            None => {
                return Err(format!(
                    "`{old_text}` not found within symbol `{}`",
                    sym.name
                ));
            }
        }
    };

    let effective_range = (sym.effective_start(), sym.byte_range.1);
    let new_content = apply_splice(file_content, effective_range, new_body.as_bytes());
    Ok((new_content, count))
}

/// Return the leading whitespace of the first non-blank line.
fn indent_of_first_nonempty<'a>(lines: &[&'a str]) -> &'a str {
    for line in lines {
        let trimmed = line.trim_start();
        if !trimmed.is_empty() {
            return &line[..line.len() - trimmed.len()];
        }
    }
    ""
}

/// Re-indent `line` from `old_base` indentation to `file_base`.
fn reindent_line(line: &str, old_base: &str, file_base: &str) -> String {
    if line.trim().is_empty() {
        return String::new();
    }
    match line.strip_prefix(old_base) {
        Some(rest) => format!("{file_base}{rest}"),
        None => {
            // Line has different indent depth than the base.
            let line_indent = line.len() - line.trim_start().len();
            let old_indent = old_base.len();
            if line_indent < old_indent {
                // Less indented (e.g. closing brace) — preserve relative de-indent.
                let deficit = old_indent - line_indent;
                if file_base.len() > deficit {
                    format!(
                        "{}{}",
                        &file_base[..file_base.len() - deficit],
                        line.trim_start()
                    )
                } else {
                    line.trim_start().to_string()
                }
            } else {
                // More indented but prefix mismatch (tabs vs spaces mix).
                let extra = &line[old_indent..line_indent];
                format!("{file_base}{extra}{}", line.trim_start())
            }
        }
    }
}

/// Attempt a whitespace-flexible find-and-replace within `body`.
///
/// When an exact match of `old_text` fails, this tries matching lines
/// with leading whitespace stripped.  If found, `new_text` is re-indented
/// to match the file's actual indentation before replacement.
///
/// Returns `Some((new_body, count))` on success, `None` if no flexible
/// match is found either.
pub(crate) fn try_whitespace_flexible_replace(
    body: &str,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
) -> Option<(String, usize)> {
    let body_lines: Vec<&str> = body.lines().collect();
    let old_lines: Vec<&str> = old_text.lines().collect();

    if old_lines.is_empty() || old_lines.iter().all(|l| l.trim().is_empty()) {
        return None;
    }

    let old_trimmed: Vec<&str> = old_lines.iter().map(|l| l.trim_start()).collect();
    let window = old_trimmed.len();

    // Find matching positions (line-aligned, trimmed comparison).
    let mut matches: Vec<usize> = Vec::new();
    for start in 0..=body_lines.len().saturating_sub(window) {
        let hit = old_trimmed
            .iter()
            .enumerate()
            .all(|(i, ot)| body_lines[start + i].trim_start() == *ot);
        if hit {
            matches.push(start);
            if !replace_all {
                break;
            }
        }
    }

    if matches.is_empty() {
        return None;
    }

    // Pre-compute byte offset of each line start.
    let mut line_starts: Vec<usize> = vec![0];
    for (i, b) in body.bytes().enumerate() {
        if b == b'\n' {
            line_starts.push(i + 1);
        }
    }

    let count = matches.len();
    let mut result = body.to_string();

    // Process in reverse so earlier byte offsets remain valid.
    for &m in matches.iter().rev() {
        let byte_start = line_starts[m];
        let byte_end = if m + window < line_starts.len() {
            line_starts[m + window]
        } else {
            body.len()
        };

        let matched_lines = &body_lines[m..m + window];
        let old_base = indent_of_first_nonempty(&old_lines);
        let file_base = indent_of_first_nonempty(matched_lines);

        let reindented: Vec<String> = new_text
            .lines()
            .map(|l| reindent_line(l, old_base, file_base))
            .collect();
        let mut replacement = reindented.join("\n");

        // Preserve trailing newline when the matched region included one.
        if byte_end > byte_start
            && result.as_bytes().get(byte_end - 1) == Some(&b'\n')
            && !replacement.ends_with('\n')
        {
            replacement.push('\n');
        }

        result.replace_range(byte_start..byte_end, &replacement);
    }

    Some((result, count))
}

/// The same edit-within match selection used by the MCP writer and Embed.
/// Errors carry no source text or search needle so callers can apply their
/// own bounded, secret-safe presentation policy.
pub(crate) struct WithinSelection {
    pub new_body: String,
    pub count: usize,
    pub untargeted_extra: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WithinSelectionError {
    InvalidSpan,
    InvalidUtf8,
    ConflictingTargeting,
    OccurrenceOutOfRange { requested: u32, total: usize },
    NotFound,
}

pub(crate) fn select_edit_within_body(
    file_content: &[u8],
    sym: &SymbolRecord,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
    occurrence: Option<u32>,
    near_line: Option<u32>,
) -> Result<WithinSelection, WithinSelectionError> {
    let sym_start = sym.effective_start() as usize;
    let sym_end = sym.byte_range.1 as usize;
    let body = file_content
        .get(sym_start..sym_end)
        .ok_or(WithinSelectionError::InvalidSpan)?;
    let body_str = std::str::from_utf8(body).map_err(|_| WithinSelectionError::InvalidUtf8)?;
    let line_ending = detect_line_ending(file_content);
    let normalized_old = normalize_line_endings(old_text.as_bytes(), line_ending);
    let normalized_old_str =
        String::from_utf8(normalized_old).unwrap_or_else(|_| old_text.to_string());
    let normalized_new = normalize_line_endings(new_text.as_bytes(), line_ending);
    let normalized_new_str =
        String::from_utf8(normalized_new).unwrap_or_else(|_| new_text.to_string());
    let targeting_modes = usize::from(replace_all)
        + usize::from(occurrence.is_some())
        + usize::from(near_line.is_some());
    if targeting_modes > 1 {
        return Err(WithinSelectionError::ConflictingTargeting);
    }
    let (new_body, count, untargeted_extra) = if replace_all {
        let count = body_str.matches(&normalized_old_str).count();
        if count > 0 {
            (
                body_str.replace(&normalized_old_str, &normalized_new_str),
                count,
                0,
            )
        } else {
            match try_whitespace_flexible_replace(
                body_str,
                &normalized_old_str,
                &normalized_new_str,
                true,
            ) {
                Some((body, count)) => (body, count, 0),
                None => return Err(WithinSelectionError::NotFound),
            }
        }
    } else if occurrence.is_some() || near_line.is_some() {
        let positions: Vec<usize> = body_str
            .match_indices(normalized_old_str.as_str())
            .map(|(pos, _)| pos)
            .collect();
        if positions.is_empty() {
            return Err(WithinSelectionError::NotFound);
        }
        let index = if let Some(n) = occurrence {
            let n_usize = n as usize;
            if n_usize == 0 || n_usize > positions.len() {
                return Err(WithinSelectionError::OccurrenceOutOfRange {
                    requested: n,
                    total: positions.len(),
                });
            }
            n_usize - 1
        } else {
            let target = i64::from(near_line.unwrap_or(1));
            let line_of = |pos: usize| {
                1 + file_content[..sym_start + pos]
                    .iter()
                    .filter(|&&byte| byte == b'\n')
                    .count() as i64
            };
            (0..positions.len())
                .min_by_key(|&i| (line_of(positions[i]) - target).abs())
                .unwrap_or(0)
        };
        let pos = positions[index];
        let mut body = String::with_capacity(body_str.len() + normalized_new_str.len());
        body.push_str(&body_str[..pos]);
        body.push_str(&normalized_new_str);
        body.push_str(&body_str[pos + normalized_old_str.len()..]);
        (body, 1, 0)
    } else if body_str.contains(normalized_old_str.as_str()) {
        (
            body_str.replacen(&normalized_old_str, &normalized_new_str, 1),
            1,
            body_str
                .matches(&normalized_old_str)
                .count()
                .saturating_sub(1),
        )
    } else {
        match try_whitespace_flexible_replace(
            body_str,
            &normalized_old_str,
            &normalized_new_str,
            false,
        ) {
            Some((body, count)) => (body, count, 0),
            None => return Err(WithinSelectionError::NotFound),
        }
    };
    Ok(WithinSelection {
        new_body,
        count,
        untargeted_extra,
    })
}

#[cfg(test)]
mod rust_insert_boundary_tests {
    use super::*;
    use crate::domain::LanguageId;

    fn list_symbol(source: &str, text: &str) -> SymbolRecord {
        let start = source.find(text).unwrap() as u32;
        SymbolRecord {
            name: text.to_string(),
            kind: crate::domain::SymbolKind::Variable,
            depth: 1,
            sort_order: 0,
            byte_range: (start, start + text.len() as u32),
            line_range: (0, 0),
            doc_byte_range: None,
            item_byte_range: None,
        }
    }

    #[test]
    fn one_line_list_members_of_other_languages_splice_only_their_own_bytes() {
        for (path, language, source, member, replacement, replaced, deleted) in [
            (
                "a.rs",
                LanguageId::Rust,
                "enum Color { Red, Green, Blue }\n",
                "Green",
                "Teal",
                "enum Color { Red, Teal, Blue }\n",
                "enum Color { Red, Blue }\n",
            ),
            (
                "a.json",
                LanguageId::Json,
                "{\"a\": 1, \"b\": 2}\n",
                "\"a\": 1",
                "\"a\": 3",
                "{\"a\": 3, \"b\": 2}\n",
                "{\"b\": 2}\n",
            ),
        ] {
            let symbol = list_symbol(source, member);
            let member_of = list_member(
                &SourceTree::new(source.as_bytes(), &language, path),
                &symbol,
            );
            assert!(member_of.is_some(), "{path}");
            let prepared =
                prepare_replace(source.as_bytes(), &symbol, replacement, member_of).unwrap();
            assert_eq!(String::from_utf8(prepared.new_content).unwrap(), replaced);
            let removed = build_delete(source.as_bytes(), &symbol, LineEnding::Lf, member_of);
            assert_eq!(String::from_utf8(removed).unwrap(), deleted);
        }
    }

    fn target(source: &str) -> SymbolRecord {
        let (symbols, _, _, _, _) =
            crate::parsing::parse_source(source, &LanguageId::Rust, false).unwrap();
        symbols
            .into_iter()
            .find(|symbol| symbol.name == "target")
            .unwrap()
    }

    #[test]
    fn edits_never_split_a_comment_or_touch_a_neighbour() {
        use LanguageId::{C, JavaScript as Js, Rust, TypeScript as Ts};
        // (language, source, new body, after delete, after replace)
        let table = [
            (
                Rust,
                "/** Doc.\n */ fn target() {}\n",
                "fn target() { new(); }",
                None,
                Some("/** Doc.\n */ fn target() { new(); }\n"),
            ),
            (
                Js,
                "/* licence\n */ function target() {}\n",
                "function target() { go(); }",
                Some("/* licence\n */\n"),
                Some("/* licence\n */ function target() { go(); }\n"),
            ),
            (
                C,
                "/* licence\n */ void target(void) {}\n",
                "void target(void) { go(); }",
                Some("/* licence\n */\n"),
                Some("/* licence\n */ void target(void) { go(); }\n"),
            ),
            (
                Js,
                "/* licence\r\n */ function target() {}\r\nfunction after() {}\r\n",
                "function target() { go(); }",
                Some("/* licence\r\n */\r\nfunction after() {}\r\n"),
                Some("/* licence\r\n */ function target() { go(); }\r\nfunction after() {}\r\n"),
            ),
            (
                Js,
                "function target() {} /* a\n b */\n",
                "function target() { go(); }",
                Some(" /* a\n b */\n"),
                Some("function target() { go(); } /* a\n b */\n"),
            ),
            (
                C,
                "void target(void) {} /* a\r\n b */\r\n",
                "void target(void) { go(); }",
                Some(" /* a\r\n b */\r\n"),
                Some("void target(void) { go(); } /* a\r\n b */\r\n"),
            ),
            (
                Ts,
                "/* istanbul ignore next */ function target() {}\n",
                "function target() { go(); }",
                Some("/* istanbul ignore next */\n"),
                Some("/* istanbul ignore next */ function target() { go(); }\n"),
            ),
            (
                Rust,
                "#[inline] fn before() {}\nfn target() {}\n",
                "fn target() { new(); }",
                Some("#[inline] fn before() {}\n"),
                Some("#[inline] fn before() {}\nfn target() { new(); }\n"),
            ),
            (
                Rust,
                "fn before() {} fn target() {}\n",
                "fn target() { new(); }",
                Some("fn before() {}\n"),
                Some("fn before() {} fn target() { new(); }\n"),
            ),
            (
                Rust,
                "fn target() {} fn after() {}\n",
                "fn target() { new(); }",
                Some(" fn after() {}\n"),
                Some("fn target() { new(); } fn after() {}\n"),
            ),
        ];

        for (language, source, new_body, deleted, replaced) in table {
            let (symbols, _, _, _, _) =
                crate::parsing::parse_source(source, &language, false).unwrap();
            let symbol = symbols.iter().find(|s| s.name == "target").unwrap();
            let bytes = source.as_bytes();
            if let Some(expected) = deleted {
                let removed = build_delete(bytes, symbol, detect_line_ending(bytes), None);
                assert_eq!(String::from_utf8(removed).unwrap(), expected, "{source:?}");
            }
            if let Some(expected) = replaced {
                let prepared = prepare_replace(bytes, symbol, new_body, None).unwrap();
                assert_eq!(
                    String::from_utf8(prepared.new_content).unwrap(),
                    expected,
                    "{source:?}"
                );
            }
            if source.starts_with("/* licence") && language != Rust {
                let ending = detect_line_ending(bytes);
                assert!(
                    build_insert_before(bytes, symbol, "x();", ending, &language).is_err(),
                    "{source:?}"
                );
            }
        }
    }

    #[test]
    fn rust_insert_before_preserves_owned_prefix_and_warm_metadata() {
        let fixtures = [
            ("#[cfg(any())]\nfn target() { unavailable(); }\n", 0),
            ("#[cfg(any())]\nmake_type!(target);\n", 0),
            (
                "mod nested {\n    #[cfg(any())]\n    make_type!(target);\n}\n",
                "mod nested {\n".len(),
            ),
            (
                "#[allow(dead_code)]\n/// target docs\n#[inline]\nfn target() {}\n",
                0,
            ),
            (
                "/// docs\n#[cfg_attr(\n    all(),\n    allow(dead_code)\n)]\n/** more docs */\nfn target() {}\n",
                0,
            ),
            ("#[derive(Debug, Clone)]\nstruct target;\n", 0),
            (
                "#[cfg(all())]\n#[cfg_attr(all(), inline)]\n/// docs\nfn target() {}\n",
                0,
            ),
            ("/// docs\n\n#[inline]\nfn target() {}\n", 0),
            (
                "struct S;\nimpl S {\n    #[inline]\n    fn target() {}\n}\n",
                "struct S;\nimpl S {\n".len(),
            ),
            (
                "/*! crate docs */\nfn target() {}\n",
                "/*! crate docs */\n".len(),
            ),
            (
                "mod nested {\n    #![allow(dead_code)]\n    //! module docs\n    #[inline]\n    fn target() {}\n}\n",
                58,
            ),
            ("#![allow(dead_code)]\n//! crate docs\nfn target() {}\n", 36),
            (
                "fn previous() {}\n#[allow(dead_code)]\n// between attribute and item\nfn target() {}\n",
                17,
            ),
        ];
        for (lf, expected_lf_start) in fixtures {
            for newline in ["\n", "\r\n"] {
                let source = lf.replace('\n', newline);
                let expected = lf[..expected_lf_start].replace('\n', newline).len();
                let mut symbol = target(&source);
                // A warm snapshot can contain only the original core range.
                symbol.item_byte_range = Some(symbol.byte_range);
                symbol.doc_byte_range = None;
                let edited = build_insert_before(
                    source.as_bytes(),
                    &symbol,
                    "fn inserted() {}",
                    detect_line_ending(source.as_bytes()),
                    &LanguageId::Rust,
                )
                .unwrap();
                let inserted = String::from_utf8(edited).unwrap();
                let start = inserted.find("fn inserted() {}").unwrap();
                let indentation = source[expected..]
                    .bytes()
                    .take_while(|byte| *byte == b' ')
                    .count();
                assert_eq!(start, expected + indentation, "{source:?}");
                assert_eq!(&inserted[..expected], &source[..expected]);
                assert!(inserted.ends_with(&source[expected..]), "{inserted:?}");
            }
        }
    }

    #[test]
    fn rust_insert_before_keeps_disabled_code_disabled() {
        let source = "#[cfg(feature = \"enabled\")]\nfn target() { unavailable(); }\n";
        let symbol = target(source);
        let edited = build_insert_before(
            source.as_bytes(),
            &symbol,
            "pub fn inserted() {}",
            LineEnding::Lf,
            &LanguageId::Rust,
        )
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("probe.rs");
        std::fs::write(&path, edited).unwrap();
        let compile = |enabled: bool| {
            let mut command = crate::process_util::hidden_command("rustc");
            command
                .arg("--crate-type=lib")
                .arg("--edition=2024")
                .arg(&path)
                .arg("--out-dir")
                .arg(directory.path());
            if enabled {
                command.arg("--cfg").arg("feature=\"enabled\"");
            }
            command.output().unwrap()
        };
        assert!(
            compile(false).status.success(),
            "insertion exposed disabled code"
        );
        assert!(
            !compile(true).status.success(),
            "feature guard no longer belongs to target"
        );
    }

    #[test]
    fn rust_insert_before_refuses_unproven_or_inline_boundaries() {
        let source = "#[inline]\nfn target() {}\n";
        let mut symbol = target(source);
        symbol.byte_range.1 -= 1;
        assert!(insert_before_position(source.as_bytes(), &symbol, &LanguageId::Rust).is_err());

        let source = "mod nested { #[inline] fn target() {} }";
        let symbol = target(source);
        assert!(insert_before_position(source.as_bytes(), &symbol, &LanguageId::Rust).is_err());
    }

    #[test]
    fn rust_insert_before_footprint_covers_the_attribute_prefix() {
        let source = "#[inline]\nfn target() {}\n";
        let symbol = target(source);
        let position =
            insert_before_position(source.as_bytes(), &symbol, &LanguageId::Rust).unwrap();
        assert!(splice_footprints_overlap(
            SpliceFootprint::Insert(position),
            SpliceFootprint::Bytes(0, symbol.byte_range.0),
        ));
        let inserted = build_insert_before_at_position(
            source.as_bytes(),
            &symbol,
            "fn inserted() {}",
            LineEnding::Lf,
            position,
            &[],
        );
        assert!(inserted.starts_with(b"fn inserted() {}"));
        assert!(inserted.ends_with(source.as_bytes()));
    }

    #[test]
    fn rust_insert_before_keeps_other_languages_on_their_existing_boundary() {
        let source = "def target():\n    pass\n";
        let (symbols, _, _, _, _) =
            crate::parsing::parse_source(source, &LanguageId::Python, false).unwrap();
        let symbol = symbols
            .iter()
            .find(|symbol| symbol.name == "target")
            .unwrap();
        let inserted = build_insert_before(
            source.as_bytes(),
            symbol,
            "# inserted",
            LineEnding::Lf,
            &LanguageId::Python,
        )
        .unwrap();
        assert!(inserted.starts_with(b"# inserted"));
        assert!(inserted.ends_with(source.as_bytes()));
    }
}

// ---------------------------------------------------------------------------
