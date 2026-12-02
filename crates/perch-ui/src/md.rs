//! Chat Markdown (port of `md.ts`): GitHub flavour with hard line breaks, raw HTML shown as
//! text, links open in a new tab and keep only safe schemes (chat text comes from agents).
//!
//! The parser is a hand port of the parts of marked 16 (the TS baseline's renderer: `gfm`,
//! `breaks`) that chat text uses: its block and inline rules are regexes there, written out as
//! small scanners here, in the same order and with the same quirks, so the output matches
//! (`tests/md/fixture.json` is marked's output for a corpus; see the parity test). Stricter
//! than marked + md.ts:
//! protocol-relative links are refused (see [`safe`]) and text after an inline `<pre>`/`<code>`
//! tag is still escaped. Work is bounded: nesting deeper than [`MAX_DEPTH`] stays text and the
//! emphasis delimiter search has a budget per call.

use std::cell::RefCell;
use std::collections::HashMap;

/// Deepest nesting of block quotes / lists and of inline spans that is still parsed.
const MAX_DEPTH: usize = 24;
/// Scanner steps per [`render`] call for the searches that marked does with backtracking
/// regexes (emphasis delimiters, link labels, destinations and titles), quadratic on
/// pathological input such as `*a **b` or `[`` ` ``](` repeated. When they run out, the rest
/// is text.
const BUDGET: usize = 500_000;

thread_local! {
    static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Take `n` steps from the budget; false when it is used up.
fn charge(n: usize) -> bool {
    STEPS.with(|s| match s.get().checked_sub(n) {
        Some(r) => {
            s.set(r);
            true
        }
        None => false,
    })
}

fn esc_into(o: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            _ => o.push(c),
        }
    }
}

/// marked's `escape(s)` (without `encode`): an `&` that starts an entity (`&amp;`, `&#169;`,
/// `&#xA9;`) is kept, so the browser decodes it.
fn esc_text(o: &mut String, s: &str) {
    for (i, c) in s.char_indices() {
        if c == '&' && entity_len(&s[i..]).is_some() {
            o.push('&');
        } else {
            esc_into(o, c.encode_utf8(&mut [0; 4]));
        }
    }
}

/// `&(#\d{1,7}|#[Xx][a-fA-F0-9]{1,6}|\w+);` at the start of `s`.
fn entity_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let (from, max, ok): (usize, usize, fn(u8) -> bool) = match (b.get(1), b.get(2)) {
        (Some(b'#'), Some(b'x' | b'X')) => (3, 6, |c| c.is_ascii_hexdigit()),
        (Some(b'#'), _) => (2, 7, |c| c.is_ascii_digit()),
        _ => (1, usize::MAX, is_word),
    };
    let n = b[from.min(b.len())..]
        .iter()
        .take_while(|&&c| ok(c))
        .count();
    (n >= 1 && n <= max && b.get(from + n) == Some(&b';')).then_some(from + n + 1)
}

/// Only web, mail, in-page and same-server links: never `javascript:` or `data:`.
/// Deliberate tightening over `md.ts`: protocol-relative `//host` (and `/\host`) links, which
/// leave the server, are refused too (acceptance matrix U-2).
pub fn safe(href: &str) -> &str {
    let l = href.get(..7).unwrap_or(href).to_ascii_lowercase();
    let same_server = href.starts_with('/') && !href[1..].starts_with(['/', '\\']);
    if l.starts_with("http:")
        || l.starts_with("https:")
        || l.starts_with("mailto:")
        || href.starts_with('#')
        || same_server
    {
        href
    } else {
        "#"
    }
}

// ---------------------------------------------------------------- small scanners

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// JS `\s`.
fn ws(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// `\s*` at the start of `t`: its length.
fn wsl(t: &str) -> usize {
    t.len() - t.trim_start_matches(ws).len()
}

/// `[\p{P}\p{S}]`, approximated outside ASCII as "neither alphanumeric nor whitespace".
fn punct(c: char) -> bool {
    if c.is_ascii() {
        c.is_ascii_punctuation()
    } else {
        !c.is_alphanumeric() && !ws(c)
    }
}

fn line(s: &str) -> &str {
    &s[..s.find('\n').unwrap_or(s.len())]
}

fn lead(s: &str, c: u8) -> usize {
    s.bytes().take_while(|&b| b == c).count()
}

/// `[ \t]*` at the start of `s`: its length.
fn lead_sp(s: &str) -> usize {
    s.bytes().take_while(|&c| c == b' ' || c == b'\t').count()
}

/// `(?:[ \t]*\n)*` at the start of `s`, and `[ \t]*$` after it: the length.
fn blank_lines(s: &str) -> usize {
    let mut n = 0;
    loop {
        let j = n + lead_sp(&s[n..]);
        match s.as_bytes().get(j) {
            Some(b'\n') => n = j + 1,
            None => return j,
            Some(_) => return n,
        }
    }
}

/// ` {0,max}` then the rest.
fn indent(s: &str, max: usize) -> Option<&str> {
    let n = lead(s, b' ');
    (n <= max).then(|| &s[n..])
}

fn blank(s: &str) -> bool {
    s.bytes().all(|b| b == b' ' || b == b'\t')
}

/// `(?:\n+|$)` at the start of `s`: the length, if it matches.
fn eol_newlines(s: &str) -> Option<usize> {
    let n = lead(s, b'\n');
    (n > 0 || s.is_empty()).then_some(n)
}

/// ` *\n` at the start of `s`.
fn spaces_nl(s: &str) -> bool {
    s.as_bytes().get(lead(s, b' ')) == Some(&b'\n')
}

/// `\\(punct)` → `punct` (marked's `anyPunctuation`).
fn unescape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\\'
            && let Some(&n) = it.peek()
            && punct(n)
        {
            continue;
        }
        o.push(c);
    }
    o
}

fn starts_ci(s: &str, p: &str) -> bool {
    s.len() >= p.len() && s.as_bytes()[..p.len()].eq_ignore_ascii_case(p.as_bytes())
}

/// The longest prefix of `s` that is at most `n` bytes and ends on a char boundary.
fn cut(s: &str, n: usize) -> &str {
    let mut n = n.min(s.len());
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    &s[..n]
}

// ---------------------------------------------------------------- block rules

/// `^ {0,3}(?:[-_*][ \t]*){3,}(?:\n+|$)` with one kind of char; `tabs` false: spaces only.
fn hr(s: &str, max_indent: usize, tabs: bool) -> Option<usize> {
    let r = indent(s, max_indent)?;
    let c = *r.as_bytes().first().filter(|c| b"-_*".contains(c))?;
    let (mut n, mut i, b) = (0, 0, r.as_bytes());
    while i < b.len() && (b[i] == c || b[i] == b' ' || (tabs && b[i] == b'\t')) {
        n += (b[i] == c) as usize;
        i += 1;
    }
    let e = eol_newlines(&r[i..])?;
    (n >= 3).then_some(s.len() - r.len() + i + e)
}

/// ATX heading: (consumed, depth, text).
fn heading(s: &str) -> Option<(usize, usize, String)> {
    let r = indent(s, 3)?;
    let d = lead(r, b'#');
    let rest = &r[d..];
    if d == 0 || d > 6 || !(rest.is_empty() || rest.starts_with(ws)) {
        return None;
    }
    let l = line(rest);
    let e = s.len() - rest.len() + l.len();
    let mut text = l.trim();
    if text.ends_with('#') {
        let t = text.trim_end_matches('#');
        if t.is_empty() || t.ends_with(' ') {
            text = t.trim();
        }
    }
    Some((e + lead(&s[e..], b'\n'), d, text.to_string()))
}

/// ` {0,3}#{1,6}(?:\s|$)`: a heading that interrupts a paragraph.
fn heading_start(s: &str) -> bool {
    indent(s, 3).is_some_and(|r| {
        let d = lead(r, b'#');
        (1..=6).contains(&d) && r[d..].chars().next().is_none_or(ws)
    })
}

/// ` {0,3}(?:`{3,}(?=[^`\n]*\n)|~{3,})[^\n]*\n`: a fence that interrupts a paragraph.
fn fence_start(s: &str) -> bool {
    let Some(r) = indent(s, 3) else { return false };
    let has_nl = r.contains('\n');
    (lead(r, b'`') >= 3 && has_nl && !line(r).trim_start_matches('`').contains('`'))
        || (lead(r, b'~') >= 3 && has_nl)
}

fn quote_start(s: &str) -> bool {
    indent(s, 3).is_some_and(|r| r.starts_with('>'))
}

/// ` {0,3}(?:[*+-]|1[.)]) `: a list that interrupts a paragraph.
fn list_start(s: &str) -> bool {
    indent(s, 3).is_some_and(|r| {
        let b = r.as_bytes();
        match b.first() {
            Some(b'*' | b'+' | b'-') => b.get(1) == Some(&b' '),
            Some(b'1') => matches!(b.get(1), Some(b'.' | b')')) && b.get(2) == Some(&b' '),
            _ => false,
        }
    })
}

const BLOCK_TAGS: &str = "address article aside base basefont blockquote body caption center \
    col colgroup dd details dialog dir div dl dt fieldset figcaption figure footer form frame \
    frameset h1 h2 h3 h4 h5 h6 head header hr html iframe legend li link main menu menuitem meta \
    nav noframes ol optgroup option p param search section summary table tbody td tfoot th thead \
    title tr track ul";
const RAW_TAGS: &[&str] = &["script", "pre", "style", "textarea"];

/// `</?(?:tag)(?: +|\n|/?>)` after the `<`: the length of that, `ci` case-insensitive.
fn block_tag(s: &str, ci: bool) -> Option<usize> {
    let o = s.starts_with('/') as usize;
    let r = &s[o..];
    let n = r.bytes().take_while(|c| c.is_ascii_alphanumeric()).count();
    let name = &r[..n];
    let known = BLOCK_TAGS.split(' ').any(|t| {
        if ci {
            t.eq_ignore_ascii_case(name)
        } else {
            t == name
        }
    });
    let t = &r[n..];
    let end = if t.starts_with(' ') {
        lead(t, b' ')
    } else if t.starts_with('\n') || t.starts_with('>') {
        1
    } else if t.starts_with("/>") {
        2
    } else {
        return None;
    };
    known.then_some(o + n + end)
}

/// `</?(?:tag)(?: +|\n|/?>)|<(?:script|pre|style|textarea|!--)`: HTML that interrupts a
/// paragraph (no indent, case-sensitive).
fn html_start(s: &str) -> bool {
    s.strip_prefix('<').is_some_and(|r| {
        block_tag(r, false).is_some()
            || RAW_TAGS.iter().any(|t| r.starts_with(t))
            || r.starts_with("!--")
    })
}

/// A paragraph line `s` that ends the paragraph before it (`gfm`: also a table).
fn para_interrupt(s: &str, gfm: bool) -> bool {
    let l = line(s);
    l.is_empty()
        || (blank_spaces(l) && s.len() > l.len())
        || hr(s, 3, true).is_some()
        || heading_start(s)
        || (gfm && table_shape(s).is_some())
        || quote_start(s)
        || fence_start(s)
        || list_start(s)
        || html_start(s)
}

/// ` +` (a line of spaces only, at least one).
fn blank_spaces(l: &str) -> bool {
    !l.is_empty() && l.bytes().all(|b| b == b' ')
}

/// Paragraph: (length) of `[^\n]+(?:\n(?!interrupt)[^\n]+)*`.
fn paragraph(s: &str, gfm: bool) -> Option<usize> {
    let mut e = line(s).len();
    if e == 0 {
        return None;
    }
    while e < s.len() && !para_interrupt(&s[e + 1..], gfm) {
        e += 1 + line(&s[e + 1..]).len();
    }
    Some(e)
}

/// Indented code: (consumed, text).
fn indented_code(s: &str) -> Option<(usize, String)> {
    let b = s.as_bytes();
    let mut i = 0;
    loop {
        let l = &s[i..];
        let p = if l.starts_with("    ") {
            4
        } else {
            let n = lead(l, b' ');
            if n <= 3 && l.as_bytes().get(n) == Some(&b'\t') {
                n + 1
            } else {
                break;
            }
        };
        let n = line(&l[p..]).len();
        if n == 0 {
            break;
        }
        i += p + n;
        if i >= b.len() {
            break;
        }
        i += 1; // the '\n'
        i += blank_lines(&s[i..]);
    }
    if i == 0 {
        return None;
    }
    let text = s[..i]
        .split('\n')
        .map(|l| {
            let n = lead(l, b' ');
            if n > 0 {
                &l[n.min(4)..]
            } else {
                l.strip_prefix('\t').unwrap_or(l)
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some((i, text.trim_end_matches('\n').to_string()))
}

/// Fenced code: (consumed, info string, text).
fn fences(s: &str) -> Option<(usize, String, String)> {
    let r = indent(s, 3)?;
    let c = *r.as_bytes().first().filter(|&&c| c == b'`' || c == b'~')?;
    let n = lead(r, c);
    let info = line(&r[n..]);
    if n < 3 || (c == b'`' && info.contains('`')) {
        return None;
    }
    let fence = &r[..n];
    let lang = unescape(info.trim());
    let mut start = s.len() - r.len() + n + info.len();
    // The closing fence: ` {0,3}` the fence `[~`]* *` and the end of the line.
    let close = |t: &str| {
        indent(t, 3).is_some_and(|u| {
            u.starts_with(fence)
                && line(u)[n..]
                    .trim_start_matches(['~', '`'])
                    .trim_start_matches(' ')
                    .is_empty()
        })
    };
    let (end, content) = if start == s.len() {
        (start, "")
    } else {
        start += 1;
        if close(&s[start..]) {
            (start + line(&s[start..]).len(), "")
        } else {
            let mut k = start;
            loop {
                match s[k..].find('\n') {
                    Some(j) if close(&s[k + j + 1..]) => {
                        let at = k + j + 1;
                        break (at + line(&s[at..]).len(), &s[start..k + j]);
                    }
                    Some(j) if k + j + 1 == s.len() => break (s.len(), &s[start..k + j]),
                    Some(j) => k += j + 1,
                    None => break (s.len(), &s[start..]),
                }
            }
        }
    };
    // marked's indentCodeCompensation (backtick fences only)
    let pad = s.len() - s.trim_start().len();
    let text = if s.as_bytes()[0].is_ascii_whitespace() && s.trim_start().starts_with("```") {
        content
            .split('\n')
            .map(|l| {
                let n = l.len() - l.trim_start().len();
                if n >= pad { &l[pad..] } else { l }
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        content.to_string()
    };
    Some((end, lang, text))
}

/// Table delimiter row `(?:\| *)?:?-+:? *(?:\| *:?-+:? *)*(?:\| *)?` filling line `l`.
fn delim_row(l: &str) -> bool {
    let b = l.as_bytes();
    let cell = |mut i: usize| {
        i += (b.get(i) == Some(&b':')) as usize;
        let d = l[i.min(b.len())..]
            .bytes()
            .take_while(|&c| c == b'-')
            .count();
        if d == 0 {
            return None;
        }
        i += d;
        i += (b.get(i) == Some(&b':')) as usize;
        Some(i + lead(&l[i.min(b.len())..], b' '))
    };
    let mut i = 0;
    if b.first() == Some(&b'|') {
        i = 1 + lead(&l[1..], b' ');
    }
    let Some(mut i) = cell(i) else { return false };
    while b.get(i) == Some(&b'|') {
        let j = i + 1 + lead(&l[i + 1..], b' ');
        match cell(j) {
            Some(k) => i = k,
            None => {
                i = j;
                break;
            }
        }
    }
    i == b.len()
}

/// marked's gfm table regex: (consumed, header, delimiter row, rows).
fn table_shape(s: &str) -> Option<(usize, &str, &str, &str)> {
    let h = line(s).trim_start_matches(' ');
    let rest = s.get(line(s).len() + 1..)?;
    if h.is_empty() {
        return None;
    }
    let d = line(indent(rest, 3)?);
    if !delim_row(d) {
        return None;
    }
    let mut i = s.len() - rest.len() + lead(rest, b' ') + d.len();
    if i == s.len() {
        return Some((i, h, d, ""));
    }
    i += 1;
    let rows_from = i;
    while i < s.len() {
        let t = &s[i..];
        let stop = spaces_nl(t)
            || hr(t, 3, true).is_some()
            || heading_start(t)
            || quote_start(t)
            || (t.starts_with("    ") || indent(t, 3).is_some_and(|u| u.starts_with('\t')))
                && !line(t).trim_start_matches([' ', '\t']).is_empty()
            || fence_start(t)
            || list_start(t)
            || html_start(t);
        if stop {
            break;
        }
        i += line(t).len() + (i + line(t).len() < s.len()) as usize;
    }
    let rows = &s[rows_from..i];
    Some((i + lead(&s[i..], b'\n'), h, d, rows))
}

/// marked's splitCells: cells split at unescaped `|`, trimmed, edge cells dropped when empty.
fn split_cells(row: &str, count: Option<usize>) -> Vec<String> {
    let mut cells = vec![];
    let (mut from, mut esc) = (0, false);
    for (i, c) in row.char_indices() {
        if c == '|' && !esc {
            cells.push(&row[from..i]);
            from = i + 1;
        }
        esc = c == '\\' && !esc;
    }
    cells.push(&row[from..]);
    if cells.first().is_some_and(|c| c.trim().is_empty()) {
        cells.remove(0);
    }
    if cells.last().is_some_and(|c| c.trim().is_empty()) {
        cells.pop();
    }
    if let Some(n) = count {
        cells.resize(n, "");
    }
    cells.iter().map(|c| c.trim().replace("\\|", "|")).collect()
}

/// Alignment: 0 none, 1 left, 2 center, 3 right.
fn table(s: &str) -> Option<(usize, B)> {
    let (n, h, d, rows) = table_shape(s)?;
    if !d.contains(['|', ':']) {
        return None;
    }
    let header = split_cells(h, None);
    let d = d.strip_prefix('|').unwrap_or(d).trim_end_matches(' ');
    let d = d.strip_suffix('|').unwrap_or(d);
    let aligns: Vec<u8> = d
        .split('|')
        .map(|a| {
            let a = a.trim_matches(' ');
            match (a.starts_with(':'), a.ends_with(':') && a.len() > 1) {
                (true, true) => 2,
                (true, false) => 1,
                (false, true) => 3,
                _ => 0,
            }
        })
        .collect();
    if header.len() != aligns.len() {
        return None;
    }
    let rows = if rows.trim().is_empty() {
        vec![]
    } else {
        let r = rows.trim_end_matches([' ', '\t']);
        let r = r.strip_suffix('\n').unwrap_or(rows);
        r.split('\n')
            .map(|r| split_cells(r, Some(header.len())))
            .collect()
    };
    Some((n, B::Table(aligns, header, rows)))
}

/// A line that ends a setext heading's text: `bull |blockCode|fences|blockquote|heading|html|table`.
fn lheading_stop(s: &str) -> bool {
    let b = s.as_bytes();
    let bull = match b.first() {
        Some(b'*' | b'+' | b'-') => b.get(1) == Some(&b' '),
        Some(c) if c.is_ascii_digit() => {
            let d = lead_digits(s);
            d <= 9 && matches!(b.get(d), Some(b'.' | b')')) && b.get(d + 1) == Some(&b' ')
        }
        _ => false,
    };
    let more = s.len() > line(s).len();
    let l = line(s);
    let r = indent(s, 3);
    bull || s.starts_with("    ")
        || r.is_some_and(|r| {
            r.starts_with('\t')
                || r.starts_with("```")
                || r.starts_with("~~~")
                || r.starts_with('>')
                || r.starts_with('#')
                || (more
                    && r.starts_with('<')
                    && line(r)
                        .find('>')
                        .is_some_and(|i| i > 1 && i + 1 == line(r).len()))
        })
        || (more && l.contains('|') && l.bytes().all(|c| b":- |".contains(&c)))
}

fn lead_digits(s: &str) -> usize {
    s.bytes().take_while(u8::is_ascii_digit).count()
}

/// Setext heading: (consumed, depth, text).
fn lheading(s: &str) -> Option<(usize, usize, String)> {
    if lheading_stop(s) {
        return None;
    }
    let mut e = line(s).len();
    loop {
        if e >= s.len() || !charge(1) {
            return None;
        }
        let t = &s[e + 1..];
        if let Some(u) = indent(t, 3) {
            let c = u
                .as_bytes()
                .first()
                .copied()
                .filter(|&c| c == b'=' || c == b'-');
            if let Some(c) = c {
                let n = lead(u, c);
                let sp = lead(&u[n..], b' ');
                if let Some(nl) = eol_newlines(&u[n + sp..]) {
                    let end = s.len() - u.len() + n + sp + nl;
                    return Some((end, if c == b'=' { 1 } else { 2 }, s[..e].to_string()));
                }
            }
        }
        // `\s*?\n`: a blank line
        let bl = t
            .find(|c: char| !ws(c))
            .map_or(t.contains('\n'), |i| t[..i].contains('\n'));
        if line(t).is_empty() || bl || lheading_stop(t) {
            return None;
        }
        e += 1 + line(t).len();
    }
}

/// Block HTML (marked's 7 kinds, case-insensitive): its length.
fn html_block(s: &str) -> Option<usize> {
    let r = indent(s, 3)?;
    let off = s.len() - r.len();
    let t = r.strip_prefix('<')?;
    // to the end of the line, then `\n+`
    let rest_nl = |i: usize| {
        let e = i + line(&r[i..]).len();
        e + lead(&r[e..], b'\n')
    };
    let upto = |pat: &str, from: usize, nl: bool| match r[from..].find(pat) {
        Some(i) => {
            let e = from + i + pat.len();
            if nl { e + lead(&r[e..], b'\n') } else { e }
        }
        None => r.len(),
    };
    // until a blank line `(?:\n[ \t]*)+\n`, or the end
    let blank_end = |from: usize| {
        let b = r.as_bytes();
        let mut i = from;
        while let Some(j) = r[i..].find('\n') {
            let k = i + j + 1;
            let m = k + lead_sp(&r[k..]);
            if b.get(m) == Some(&b'\n') {
                let mut e = m + 1;
                while b.get(e + lead_sp(&r[e..])) == Some(&b'\n') {
                    e += lead_sp(&r[e..]) + 1;
                }
                return e;
            }
            i = k;
        }
        r.len()
    };
    let end = if let Some(tag) = RAW_TAGS
        .iter()
        .find(|tag| starts_ci(t, tag) && t[tag.len()..].starts_with(|c: char| ws(c) || c == '>'))
    {
        let close = format!("</{tag}>");
        let low = r.to_ascii_lowercase();
        let mut from = 1;
        loop {
            match low[from..].find(&close) {
                Some(i) => {
                    let e = from + i + close.len();
                    let le = e + line(&r[e..]).len();
                    if le < r.len() {
                        break le + lead(&r[le..], b'\n');
                    }
                    from = e;
                }
                None => break r.len(),
            }
        }
    } else if let Some(c) = t.strip_prefix("!--") {
        let e = if c.starts_with('>') {
            5
        } else if c.starts_with("->") {
            6
        } else {
            c.find("-->").map_or(r.len(), |i| 4 + i + 3)
        };
        rest_nl(e)
    } else if t.starts_with('?') {
        upto("?>", 2, true)
    } else if t.starts_with("![CDATA[") {
        upto("]]>", 9, true)
    } else if t.starts_with('!') && t.as_bytes().get(1).is_some_and(u8::is_ascii_alphabetic) {
        upto(">", 2, true)
    } else if let Some(n) = block_tag(t, true) {
        blank_end(1 + n)
    } else {
        // (7) a complete open or closing tag alone on its line
        let close = t.starts_with('/');
        let u = &t[close as usize..];
        let n = u.bytes().take_while(|&c| is_word(c) || c == b'-').count();
        if !u.as_bytes().first()?.is_ascii_alphabetic() || RAW_TAGS.iter().any(|x| starts_ci(u, x))
        {
            return None;
        }
        let mut i = n;
        if close {
            i += wsl(&u[i..]);
        } else {
            while let Some(k) = block_attr(&u[i..]) {
                i += k;
            }
            i += lead(&u[i..], b' ');
            i += u[i..].starts_with('/') as usize;
        }
        if !u[i..].starts_with('>') || !blank(line(&u[i + 1..])) {
            return None;
        }
        blank_end(1 + close as usize + i + 1)
    };
    Some(off + end)
}

/// Block HTML attribute ` +[a-zA-Z:_][\w.:-]*(?: *= *"[^"\n]*"| *= *'[^'\n]*'| *= *[^\s"'=<>`]+)?`.
fn block_attr(s: &str) -> Option<usize> {
    let sp = lead(s, b' ');
    let b = s.as_bytes();
    if sp == 0
        || !b
            .get(sp)
            .is_some_and(|&c| c.is_ascii_alphabetic() || c == b':' || c == b'_')
    {
        return None;
    }
    let mut i = sp
        + s[sp..]
            .bytes()
            .take_while(|&c| is_word(c) || b".:-".contains(&c))
            .count();
    let j = i + lead(&s[i..], b' ');
    if b.get(j) == Some(&b'=') {
        let k = j + 1 + lead(&s[j + 1..], b' ');
        let v = &s[k..];
        let n = match v.as_bytes().first() {
            Some(&q @ (b'"' | b'\'')) => v[1..]
                .find([q as char, '\n'])
                .filter(|&e| v.as_bytes()[1 + e] == q)
                .map(|e| e + 2),
            _ => Some(
                v.bytes()
                    .take_while(|c| !c.is_ascii_whitespace() && !b"\"'=<>`".contains(c))
                    .count(),
            )
            .filter(|&n| n > 0),
        };
        if let Some(n) = n {
            i = k + n;
        }
    }
    Some(i)
}

// ---------------------------------------------------------------- block tokens

enum B {
    /// Blank lines; true when they hold two line breaks (makes a list loose).
    Space(bool),
    Code(String, String),
    Heading(usize, String),
    Hr,
    /// Contents, raw source.
    Quote(Vec<B>, String),
    List(List),
    Html(String),
    Table(Vec<u8>, Vec<String>, Vec<Vec<String>>),
    Para(String),
    Text(String),
    /// Link reference definition: label (normalised), href, title.
    Def(String, String, String),
}

struct List {
    ordered: bool,
    start: u64,
    loose: bool,
    /// (task: checked?, contents)
    items: Vec<(Option<bool>, Vec<B>)>,
    raw: String,
}

/// marked's `blockTokens`: `top` false inside list items (lines are text, not paragraphs);
/// `clipped`: a first paragraph continues the paragraph before it (block quote continuation).
fn blocks(src: &str, top: bool, depth: usize, out: &mut Vec<B>, mut clipped: bool) {
    let mut s = src;
    while !s.is_empty() {
        let n = blank_lines(s);
        if n > 0 {
            match out.last_mut() {
                Some(last) if n == 1 => {
                    if let B::List(List { raw, .. }) | B::Quote(_, raw) = last {
                        raw.push('\n');
                    }
                }
                _ => out.push(B::Space(s[..n].matches('\n').count() >= 2)),
            }
            s = &s[n..];
            continue;
        }
        if let Some((n, text)) = indented_code(s) {
            s = &s[n..];
            match out.last_mut() {
                Some(B::Para(t) | B::Text(t)) => {
                    t.push('\n');
                    t.push_str(&text);
                }
                _ => out.push(B::Code(String::new(), text)),
            }
            continue;
        }
        let tok = if let Some((n, lang, text)) = fences(s) {
            Some((n, B::Code(lang, text)))
        } else if let Some((n, d, t)) = heading(s) {
            Some((n, B::Heading(d, t)))
        } else if let Some(n) = hr(s, 3, true) {
            Some((n, B::Hr))
        } else if depth >= MAX_DEPTH {
            None
        } else {
            blockquote(s, depth + 1).or_else(|| list(s, depth + 1))
        };
        let tok = tok.or_else(|| html_block(s).map(|n| (n, B::Html(s[..n].to_string()))));
        if tok.is_none()
            && let Some((n, d)) = def(s)
        {
            // marked: a definition right after text lines continues them
            match out.last_mut() {
                Some(B::Para(t) | B::Text(t)) => {
                    t.push('\n');
                    t.push_str(&s[..n]);
                }
                _ => out.push(d),
            }
            s = &s[n..];
            continue;
        }
        let tok = tok
            .or_else(|| table(s))
            .or_else(|| lheading(s).map(|(n, d, t)| (n, B::Heading(d, t))));
        if let Some((n, t)) = tok {
            out.push(t);
            s = &s[cut(s, n).len()..];
            continue;
        }
        if top && let Some(n) = paragraph(s, true) {
            let t = &s[..n];
            match out.last_mut() {
                Some(B::Para(p)) if clipped => {
                    p.push('\n');
                    p.push_str(t);
                }
                _ => out.push(B::Para(t.to_string())),
            }
            clipped = false;
            s = &s[n..];
            continue;
        }
        let n = line(s).len().max(1);
        let t = cut(s, n);
        match out.last_mut() {
            Some(B::Text(p)) => {
                p.push('\n');
                p.push_str(t);
            }
            _ => out.push(B::Text(t.to_string())),
        }
        s = &s[t.len().max(1).min(s.len())..];
    }
}

/// `[label]: href "title"`: (consumed, the definition).
fn def(s: &str) -> Option<(usize, B)> {
    let r = indent(s, 3)?.strip_prefix('[')?;
    let n = ref_end(r)?;
    let label = &r[..n - 1];
    let mut i = s.len() - r.len() + n;
    let b = s.as_bytes();
    if b.get(i) != Some(&b':') {
        return None;
    }
    i += 1 + lead(&s[i + 1..], b' ');
    if b.get(i) == Some(&b'\n') {
        i += 1 + lead_sp(&s[i + 1..]);
    }
    let h = &s[i..];
    let hl = if h.starts_with('<') {
        line(h).find('>')? + 1
    } else {
        h.find(ws).unwrap_or(h.len())
    };
    if hl == 0 {
        return None;
    }
    let href = h[..hl]
        .strip_prefix('<')
        .and_then(|x| x.strip_suffix('>'))
        .unwrap_or(&h[..hl]);
    let e = i + hl;
    // ` *(?:\n+|$)` after the href or the title
    let end =
        |k: usize| eol_newlines(&s[k + lead(&s[k..], b' ')..]).map(|n| k + lead(&s[k..], b' ') + n);
    let tag = label_key(label);
    let sp = lead(&s[e..], b' ');
    let mut t = e + sp;
    if s[t..].starts_with('\n') {
        t += 1 + lead_sp(&s[t + 1..]);
    }
    if t > e {
        let tt = &s[t..];
        let tl = match tt.as_bytes().first() {
            Some(b'"') => title_len(tt),
            Some(b'\'') => tt[1..]
                .find('\'')
                .filter(|&k| !tt[1..1 + k].contains("\n\n"))
                .map(|k| k + 2),
            Some(b'(') => tt[1..]
                .find([')', '('])
                .filter(|&k| tt.as_bytes()[1 + k] == b')')
                .map(|k| k + 2),
            _ => None,
        };
        if let Some(tl) = tl
            && let Some(n) = end(t + tl)
        {
            let title = unescape(&tt[1..tl - 1]);
            return Some((n, B::Def(tag, unescape(href), title)));
        }
    }
    end(e).map(|n| (n, B::Def(tag, unescape(href), String::new())))
}

/// The definitions in `bs` (first one wins), in document order.
fn collect_defs(bs: &[B], out: &mut Vec<(String, String, String)>) {
    for b in bs {
        match b {
            B::Def(t, h, ti) if !out.iter().any(|d| d.0 == *t) => {
                out.push((t.clone(), h.clone(), ti.clone()))
            }
            B::Quote(q, _) => collect_defs(q, out),
            B::List(l) => l.items.iter().for_each(|(_, bs)| collect_defs(bs, out)),
            _ => {}
        }
    }
}

/// How far marked's block quote regex reaches: `> ` lines, each with lazy paragraph lines.
fn quote_extent(s: &str) -> usize {
    let mut i = 0;
    while i < s.len() {
        let Some(r) = indent(&s[i..], 3).and_then(|r| r.strip_prefix('>')) else {
            break;
        };
        let r = r.strip_prefix(' ').unwrap_or(r);
        let mut e = s.len() - r.len();
        if let Some(n) = paragraph(r, false) {
            e += n;
        } else {
            e += line(r).len();
        }
        i = if e < s.len() { e + 1 } else { e };
    }
    i
}

fn blockquote(s: &str, depth: usize) -> Option<(usize, B)> {
    let n = quote_extent(s);
    if n == 0 {
        return None;
    }
    let mut lines: Vec<String> = s[..n]
        .trim_end_matches('\n')
        .split('\n')
        .map(String::from)
        .collect();
    let mut raw = String::new();
    let mut tokens = vec![];
    while !lines.is_empty() {
        let mut inq = false;
        let mut i = 0;
        while i < lines.len() {
            if quote_start(&lines[i]) {
                inq = true;
            } else if inq {
                break;
            }
            i += 1;
        }
        let cur: Vec<String> = lines.drain(..i).collect();
        let cur_raw = cur.join("\n");
        // a lazy `===`/`---` line is not a setext underline; then strip the `>`
        let text = cur
            .iter()
            .enumerate()
            .map(|(k, l)| {
                let r = indent(l, 3);
                if k > 0
                    && let Some(r) = r
                {
                    let c = r.bytes().next().filter(|&c| c == b'=' || c == b'-');
                    if let Some(c) = c
                        && r[lead(r, c)..].bytes().all(|b| b == b' ')
                    {
                        return format!("    {r}");
                    }
                }
                match r.and_then(|r| r.strip_prefix('>')) {
                    Some(r) => r.strip_prefix([' ', '\t']).unwrap_or(r).to_string(),
                    None => l.clone(),
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        if raw.is_empty() {
            raw = cur_raw;
        } else {
            raw = format!("{raw}\n{cur_raw}");
        }
        blocks(&text, true, depth, &mut tokens, true);
        if lines.is_empty() {
            break;
        }
        match tokens.last_mut() {
            Some(B::Code(..)) => break,
            Some(B::Quote(_, old)) => {
                let new_text = format!("{old}\n{}", lines.join("\n"));
                let old_len = old.len();
                if let Some((_, q @ B::Quote(..))) = blockquote(&new_text, depth + 1) {
                    let B::Quote(_, new_raw) = &q else {
                        unreachable!()
                    };
                    raw = format!("{}{new_raw}", cut(&raw, raw.len().saturating_sub(old_len)));
                    *tokens.last_mut().unwrap() = q;
                }
                break;
            }
            Some(B::List(l)) => {
                let new_text = format!("{}\n{}", l.raw, lines.join("\n"));
                let old_len = l.raw.len();
                let Some((_, B::List(nl))) = list(&new_text, depth) else {
                    break;
                };
                raw = format!("{}{}", cut(&raw, raw.len().saturating_sub(old_len)), nl.raw);
                lines = new_text[cut(&new_text, nl.raw.len()).len()..]
                    .split('\n')
                    .map(String::from)
                    .collect();
                *tokens.last_mut().unwrap() = B::List(nl);
            }
            _ => {}
        }
    }
    Some((raw.len(), B::Quote(tokens, raw)))
}

/// A bullet at the start of `s` (` {0,3}` allowed): (its length incl. indent, ordered, number,
/// marker or delimiter char).
fn bullet(s: &str) -> Option<(usize, bool, u64, u8)> {
    let r = indent(s, 3)?;
    let (n, o, v, c) = bullet_body(r)?;
    Some((s.len() - r.len() + n, o, v, c))
}

/// `[*+-]|\d{1,9}[.)]` at the start of `r`.
fn bullet_body(r: &str) -> Option<(usize, bool, u64, u8)> {
    match *r.as_bytes().first()? {
        c @ (b'*' | b'+' | b'-') => Some((1, false, 0, c)),
        _ => {
            let d = lead_digits(r);
            let c = *r.as_bytes().get(d)?;
            ((1..=9).contains(&d) && (c == b'.' || c == b')'))
                .then(|| (d + 1, true, r[..d].parse().unwrap_or(0), c))
        }
    }
}

/// `s` without its first `n` chars (JS `slice(n)`).
fn skip_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[i..],
        None => "",
    }
}

/// The line-start checks that end an item's continuation lines (` {0,k}` before each).
fn item_break(l: &str, k: usize) -> bool {
    let Some(r) = indent(l, k) else { return false };
    r.starts_with("```")
        || r.starts_with("~~~")
        || r.starts_with('#')
        || (r.starts_with('<')
            && (r[1..].starts_with("!--")
                || r.as_bytes().get(1).is_some_and(u8::is_ascii_alphabetic)
                    && r[2..].contains('>')))
        || bullet_body(r)
            .is_some_and(|(n, ..)| r[n..].is_empty() || r[n..].starts_with([' ', '\t']))
        || hr(l, k, false).is_some()
}

fn list(src: &str, depth: usize) -> Option<(usize, B)> {
    let (n, ordered, start, marker) = bullet(src)?;
    let r = &src[n..];
    let rb = r.as_bytes();
    if !(r.is_empty()
        || rb[0] == b'\n'
        || (matches!(rb[0], b' ' | b'\t') && rb.get(1).is_some_and(|&c| c != b'\n')))
    {
        return None;
    }
    let mut l = List {
        ordered,
        start,
        loose: false,
        items: vec![],
        raw: String::new(),
    };
    let mut texts = vec![];
    let mut s = src;
    let mut ends_blank = false;
    while !s.is_empty() {
        let Some((bl, o2, _, m2)) = bullet(s) else {
            break;
        };
        if o2 != ordered || m2 != marker {
            break;
        }
        let le = s.find('\n').map_or(s.len(), |i| i + 1);
        let cap2 = &s[bl..le];
        if !(cap2.is_empty() || cap2.starts_with([' ', '\t', '\n'])) || hr(s, 3, true).is_some() {
            break;
        }
        let mut raw = s[..le].to_string();
        if !raw.ends_with('\n') {
            raw.push('\n');
        }
        s = &s[le..];
        let first = line(cap2);
        let tabs = first.len() - first.trim_start_matches('\t').len();
        let mut cur = format!("{}{}", " ".repeat(3 * tabs), &first[tabs..]);
        let mut next = line(s);
        let mut is_blank = cur.trim().is_empty();
        let mut contents = String::new();
        let ind;
        if is_blank {
            ind = bl + 1;
        } else {
            let k = cap2.find(|c| c != ' ').unwrap_or(0);
            let k = if k > 4 { 1 } else { k };
            contents = cur[k..].to_string();
            ind = k + bl;
        }
        let mut early = false;
        if is_blank && blank(next) {
            raw.push_str(next);
            raw.push('\n');
            s = &s[(next.len() + 1).min(s.len())..];
            early = true;
        }
        if !early {
            let k = 3.min(ind - 1);
            while !s.is_empty() {
                let raw_line = line(s);
                next = raw_line;
                let no_tabs = if next.contains('\t') {
                    std::borrow::Cow::Owned(next.replace('\t', "    "))
                } else {
                    std::borrow::Cow::Borrowed(next)
                };
                if item_break(next, k) {
                    break;
                }
                let sp = no_tabs.find(|c| c != ' ');
                if sp.is_some_and(|i| i >= ind) || next.trim().is_empty() {
                    contents.push('\n');
                    contents.push_str(skip_chars(&no_tabs, ind));
                } else {
                    let cur_tabs = cur.replace('\t', "    ");
                    if is_blank
                        || cur_tabs.find(|c| c != ' ').is_some_and(|i| i >= 4)
                        || indent(&cur, k).is_some_and(|r| {
                            r.starts_with("```") || r.starts_with("~~~") || r.starts_with('#')
                        })
                        || hr(&cur, k, false).is_some()
                    {
                        break;
                    }
                    contents.push('\n');
                    contents.push_str(next);
                }
                if !is_blank && next.trim().is_empty() {
                    is_blank = true;
                }
                raw.push_str(raw_line);
                raw.push('\n');
                s = &s[(raw_line.len() + 1).min(s.len())..];
                cur.clear();
                cur.push_str(skip_chars(&no_tabs, ind));
            }
        }
        if !l.loose {
            if ends_blank {
                l.loose = true;
            } else {
                // `\n[ \t]*\n[ \t]*$`
                let t = raw.trim_end_matches([' ', '\t']);
                if let Some(t) = t.strip_suffix('\n') {
                    let t = t.trim_end_matches([' ', '\t']);
                    ends_blank = t.ends_with('\n');
                }
            }
        }
        let mut task = None;
        for (p, c) in [("[ ] ", false), ("[x] ", true), ("[X] ", true)] {
            if let Some(t) = contents.strip_prefix(p) {
                task = Some(c);
                contents = t.trim_start_matches(' ').to_string();
                break;
            }
        }
        l.raw.push_str(&raw);
        texts.push((task, contents));
    }
    let last = texts.last_mut()?;
    last.1 = last.1.trim_end().to_string();
    l.raw = l.raw.trim_end().to_string();
    for (task, text) in texts {
        let mut bs = vec![];
        blocks(&text, false, depth, &mut bs, false);
        if !l.loose {
            l.loose = bs.iter().any(|b| matches!(b, B::Space(true)));
        }
        l.items.push((task, bs));
    }
    Some((l.raw.len(), B::List(l)))
}

// ---------------------------------------------------------------- rendering

const CHECKED: &str = "<input checked=\"\" disabled=\"\" type=\"checkbox\"> ";
const UNCHECKED: &str = "<input disabled=\"\" type=\"checkbox\"> ";

fn render_blocks(o: &mut String, bs: &[B], top: bool, cx: &mut Cx, lead_html: &str) {
    let mut i = 0;
    let mut pending = lead_html;
    // marked: a run of text tokens is one paragraph (top) or plain inline text
    if !pending.is_empty() && !matches!(bs.first(), Some(B::Text(_))) {
        wrap_text(o, top, |o, _| o.push_str(pending), cx);
        pending = "";
    }
    while i < bs.len() {
        match &bs[i] {
            B::Space(_) | B::Def(..) => {}
            B::Code(lang, text) => {
                o.push_str("<pre><code");
                let lang = lang.split(ws).next().unwrap_or("");
                if !lang.is_empty() {
                    o.push_str(" class=\"language-");
                    esc_text(o, lang);
                    o.push('"');
                }
                o.push('>');
                esc_into(o, text.strip_suffix('\n').unwrap_or(text));
                o.push_str("\n</code></pre>\n");
            }
            B::Heading(d, t) => {
                o.push_str(&format!("<h{d}>"));
                inline(o, t, cx, 0);
                o.push_str(&format!("</h{d}>\n"));
            }
            B::Hr => o.push_str("<hr>\n"),
            B::Quote(q, _) => {
                o.push_str("<blockquote>\n");
                render_blocks(o, q, true, cx, "");
                o.push_str("</blockquote>\n");
            }
            B::List(l) => {
                let tag = if l.ordered { "ol" } else { "ul" };
                o.push('<');
                o.push_str(tag);
                if l.ordered && l.start != 1 {
                    o.push_str(&format!(" start=\"{}\"", l.start));
                }
                o.push_str(">\n");
                for (task, bs) in &l.items {
                    o.push_str("<li>");
                    let cb = match task {
                        Some(true) => CHECKED,
                        Some(false) => UNCHECKED,
                        None => "",
                    };
                    if l.loose {
                        render_blocks(o, bs, true, cx, cb);
                    } else {
                        o.push_str(cb);
                        render_blocks(o, bs, false, cx, "");
                    }
                    o.push_str("</li>\n");
                }
                o.push_str("</");
                o.push_str(tag);
                o.push_str(">\n");
            }
            B::Html(t) => esc_into(o, t),
            B::Table(aligns, head, rows) => {
                o.push_str("<div class=\"tbl\"><table><thead><tr>");
                let cell = |o: &mut String, tag: &str, k: usize, t: &str, cx: &mut Cx| {
                    o.push('<');
                    o.push_str(tag);
                    o.push_str(match aligns.get(k) {
                        Some(1) => " style=\"text-align:left\"",
                        Some(2) => " style=\"text-align:center\"",
                        Some(3) => " style=\"text-align:right\"",
                        _ => "",
                    });
                    o.push('>');
                    inline(o, t, cx, 0);
                    o.push_str("</");
                    o.push_str(tag);
                    o.push('>');
                };
                for (k, t) in head.iter().enumerate() {
                    cell(o, "th", k, t, cx);
                }
                o.push_str("</tr></thead><tbody>");
                for r in rows {
                    o.push_str("<tr>");
                    for (k, t) in r.iter().enumerate() {
                        cell(o, "td", k, t, cx);
                    }
                    o.push_str("</tr>");
                }
                o.push_str("</tbody></table></div>");
            }
            B::Para(t) => {
                o.push_str("<p>");
                inline(o, t, cx, 0);
                o.push_str("</p>\n");
            }
            B::Text(_) => {
                let from = i;
                while i + 1 < bs.len() && matches!(bs[i + 1], B::Text(_)) {
                    i += 1;
                }
                let lead = std::mem::take(&mut pending);
                wrap_text(
                    o,
                    top,
                    |o, cx| {
                        if !lead.is_empty() {
                            o.push_str(lead);
                            o.push('\n');
                        }
                        for (k, b) in bs[from..=i].iter().enumerate() {
                            if let B::Text(t) = b {
                                if k > 0 {
                                    o.push('\n');
                                }
                                inline(o, t, cx, 0);
                            }
                        }
                    },
                    cx,
                );
            }
        }
        i += 1;
    }
}

fn wrap_text(o: &mut String, top: bool, f: impl FnOnce(&mut String, &mut Cx), cx: &mut Cx) {
    if top {
        o.push_str("<p>");
    }
    f(o, cx);
    if top {
        o.push_str("</p>\n");
    }
}

// ---------------------------------------------------------------- inline

struct Cx {
    /// marked's `inLink`: inside a link's text or after an `<a ...>` tag (no autolinks).
    in_link: bool,
    /// Link reference definitions: label (normalised), href, title.
    links: Vec<(String, String, String)>,
}

/// A reference label as definitions are looked up: whitespace runs as one space, lower case.
fn label_key(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// marked's `reflink` (`[text][ref]`) or `nolink` (`[ref]`, `[ref][]`) at the start of `s`:
/// (length, text, ref).
fn ref_link(s: &str) -> Option<(usize, &str, &str)> {
    let i = s.starts_with('!') as usize + 1;
    if let Some(e) = label_end(s, i)
        && s[e + 1..].starts_with('[')
        && let Some(k) = ref_end(&s[e + 2..])
    {
        return Some((e + 2 + k, &s[i..e], &s[e + 2..e + 1 + k]));
    }
    let k = ref_end(&s[i..])?;
    let n = i + k + if s[i + k..].starts_with("[]") { 2 } else { 0 };
    Some((n, &s[i..i + k - 1], &s[i..i + k - 1]))
}

/// marked's `prevChar` before an emphasis delimiter.
#[derive(Clone, Copy)]
enum Prev {
    None,
    Char(char),
    /// JS sees half of a surrogate pair after an astral char: neither letter nor punctuation.
    Other,
}

/// A run of `*` or `_` and how marked's right-delimiter regex classes it.
struct Run {
    /// Byte offset of the char before the run, the run, its length.
    c: usize,
    start: usize,
    len: usize,
    /// 0 none, 1 right, 2 left, 3 either
    class: u8,
}

fn email_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b".!#$%&'*+/=?_`{|}~-".contains(&c)
}

/// For each byte offset: does `[email chars]+@` start there?
fn email_reach(s: &str) -> Vec<bool> {
    let b = s.as_bytes();
    let mut at = vec![false; b.len() + 1];
    for i in (0..b.len()).rev() {
        at[i] = email_char(b[i]) && (b.get(i + 1) == Some(&b'@') || at[i + 1]);
    }
    at
}

/// marked's emphasis mask: escapes become `++`, links, code spans and tags `[aaa]`.
fn mask(src: &str, cx: &Cx) -> Vec<u8> {
    let mut m = src.as_bytes().to_vec();
    let mut i = 0;
    // reference links to known (lower-case) labels
    while !cx.links.is_empty() && i < m.len() {
        let n = if m[i] == b'[' || m[i..].starts_with(b"![") {
            ref_link(&src[i..])
        } else {
            None
        };
        match n {
            // `nolink(?!\()`
            Some((n, _, _)) if src[i + n..].starts_with('(') && !src[i..i + n].contains("][") => {
                i += 1
            }
            Some((n, _, r)) => {
                if cx.links.iter().any(|l| l.0 == r) {
                    m[i] = b'[';
                    m[i + 1..i + n - 1].fill(b'a');
                    m[i + n - 1] = b']';
                }
                i += n;
            }
            None => i += 1,
        }
    }
    let mut i = 0;
    while i < m.len() {
        if m[i] == b'\\'
            && let Some(c) = src[i + 1..].chars().next()
            && punct(c)
        {
            let n = 1 + c.len_utf8();
            m[i..i + n].fill(b'+');
            i += n;
        } else {
            i += 1;
        }
    }
    let mut i = 0;
    while i < m.len() {
        let n = match m[i] {
            b'[' => skip_link(&m[i..]),
            b'`' if i == 0 || m[i - 1] != b'`' => skip_code(&m[i..]),
            b'<' if m.get(i + 1) != Some(&b' ') => m[i + 1..]
                .iter()
                .position(|&c| c == b'<' || c == b'>')
                .filter(|&k| m[i + 1 + k] == b'>')
                .map(|k| k + 2),
            _ => None,
        };
        match n {
            Some(n) => {
                m[i] = b'[';
                m[i + 1..i + n - 1].fill(b'a');
                m[i + n - 1] = b']';
                i += n;
            }
            None => i += 1,
        }
    }
    m
}

fn run_len(b: &[u8], c: u8) -> usize {
    b.iter().take_while(|&&x| x == c).count()
}

/// blockSkip's link: `[label](dest)` with simple code spans in the label.
fn skip_link(b: &[u8]) -> Option<usize> {
    let mut i = 1;
    loop {
        if !charge(1) {
            return None;
        }
        match *b.get(i)? {
            b']' => break,
            b'[' => return None,
            b'`' => i += skip_code(&b[i..])?,
            _ => i += 1,
        }
    }
    if b.get(i + 1) != Some(&b'(') {
        return None;
    }
    i += 2;
    loop {
        match *b.get(i)? {
            b'\\' => {
                b.get(i + 1)?;
                i += 2;
            }
            b'(' => {
                i += 1;
                loop {
                    match *b.get(i)? {
                        b'\\' => {
                            b.get(i + 1)?;
                            i += 2
                        }
                        b'(' => return None,
                        b')' => break,
                        _ => i += 1,
                    }
                }
                i += 1;
            }
            b')' => return Some(i + 1),
            _ => i += 1,
        }
    }
}

/// blockSkip's code span: `` (`+)[^`]+\1(?!`) ``.
fn skip_code(b: &[u8]) -> Option<usize> {
    let r = run_len(b, b'`');
    let k = r + b[r..].iter().take_while(|&&c| c != b'`').count();
    (k > r && k < b.len() && run_len(&b[k..], b'`') == r).then_some(k + r)
}

fn runs(m: &[u8], d: u8) -> (Vec<Run>, Vec<usize>) {
    let s = std::str::from_utf8(m).unwrap_or("");
    let p = |c: char| punct(c) && (d == b'_' || c != '~');
    let mut v = vec![];
    let mut i = 0;
    while i < m.len() {
        if m[i] != d {
            i += 1;
            continue;
        }
        let len = run_len(&m[i..], d);
        if let Some(c) = s[..i].chars().next_back() {
            let nx = s[i + len..].chars().next();
            // the regex's alternatives (1)..(6), in order
            let ps = |x: char| p(x) || ws(x);
            let class = if (p(c) && nx.is_none_or(ws)) || (!ps(c) && nx.is_none_or(ps)) {
                1
            } else if (ps(c) && nx.is_some_and(|x| !ps(x))) || (ws(c) && nx.is_some_and(p)) {
                2
            } else if (p(c) && nx.is_some_and(p))
                || (d == b'*' && !ps(c) && nx.is_some_and(|x| !ps(x)))
            {
                3
            } else {
                0
            };
            v.push(Run {
                c: i - c.len_utf8(),
                start: i,
                len,
                class,
            });
        }
        i += len;
    }
    let mut right = vec![0; v.len() + 1];
    for k in (0..v.len()).rev() {
        right[k] = right[k + 1] + (v[k].class & 1) as usize;
    }
    (v, right)
}

/// The "orphan inside strong" skip at the start of the delimiter search.
fn orphan(t: &[u8], d: u8) -> Option<usize> {
    let (two, one): (&[u8], u8) = if d == b'*' {
        (b"__", b'*')
    } else {
        (b"**", b'_')
    };
    let plain = |b: &[u8]| b.iter().take_while(|&&c| c != b'_' && c != b'*').count();
    let i = plain(t);
    if !t[i..].starts_with(two) {
        return None;
    }
    let j = i + 2 + plain(&t[i + 2..]);
    if t.get(j) != Some(&one) {
        return None;
    }
    let k = j + 1 + plain(&t[j + 1..]);
    t[k..].starts_with(two).then_some(k)
}

type Runs = (Vec<Run>, Vec<usize>);

/// marked's emStrong at `src[p..]`: (end, strong, inner start, inner end).
fn em_strong(
    src: &str,
    p: usize,
    m: &[u8],
    prev: Prev,
    rs: &Runs,
) -> Option<(usize, bool, usize, usize)> {
    let s = &src[p..];
    let d = s.as_bytes()[0];
    let l = lead(s, d);
    let nc = s[l..].chars().next()?;
    if ws(nc) {
        return None;
    }
    let pg = punct(nc) && nc != '~';
    if d == b'_' && !pg && matches!(prev, Prev::Char(c) if c.is_alphanumeric()) {
        return None;
    }
    let prev_ok = match prev {
        Prev::None => true,
        Prev::Char(c) => c != '*' && c != '_' && (ws(c) || punct(c)),
        Prev::Other => false,
    };
    if pg && !prev_ok {
        return None;
    }
    let s0 = p + l;
    let skip = orphan(&m[s0..], d).map_or(0, |n| s0 + n);
    let (rs, right) = rs;
    let first = rs.partition_point(|r| r.c < s0);
    if right[first] == 0 {
        return None;
    }
    let (mut total, mut mid) = (l as i64, 0i64);
    for r in &rs[first..] {
        if r.start < skip || r.class == 0 {
            continue;
        }
        if !charge(1) {
            return None;
        }
        let len = r.len as i64;
        if r.class == 2 {
            total += len;
            continue;
        }
        if r.class == 3 && !l.is_multiple_of(3) && (l as i64 + len) % 3 == 0 {
            mid += len;
            continue;
        }
        total -= len;
        if total > 0 {
            continue;
        }
        let rl = len.min(len + total + mid) as usize;
        let end = r.start + rl;
        return Some(if l.min(rl) % 2 == 1 {
            (end, false, p + 1, end - 1)
        } else {
            (end, true, p + 2, end - 2)
        });
    }
    None
}

/// `` (`+)([^`]|[^`][\s\S]*?[^`])\1(?!`) ``: (length, text).
fn codespan(s: &str) -> Option<(usize, String)> {
    let r = lead(s, b'`');
    let mut j = r + s[r..].chars().next()?.len_utf8();
    let q = loop {
        if !charge(1) {
            return None;
        }
        let q = j + s[j..].find('`')?;
        let n = lead(&s[q..], b'`');
        if n == r {
            break q;
        }
        j = q + n;
    };
    let mut t = s[r..q].replace('\n', " ");
    if t.contains(|c| c != ' ') && t.starts_with(' ') && t.ends_with(' ') {
        t = t[1..t.len() - 1].to_string();
    }
    Some((q + r, t))
}

/// `^( *|\\)\n(?!\s*$)` (with `breaks`, any line break).
fn br(s: &str) -> Option<usize> {
    let n = if s.starts_with("\\\n") {
        1
    } else {
        lead(s, b' ')
    };
    (s.as_bytes().get(n) == Some(&b'\n') && !s[n + 1..].trim_start_matches(ws).is_empty())
        .then_some(n + 1)
}

/// gfm `~~del~~` / `~del~`: (length, inner start, inner end).
fn del(s: &str) -> Option<(usize, usize, usize)> {
    let n = lead(s, b'~');
    let c = s[n..].chars().next()?;
    if n > 2 || ws(c) || c == '~' {
        return None;
    }
    let b = s.as_bytes();
    let mut i = n;
    loop {
        if !charge(1) {
            return None;
        }
        let (ul, ok) = if b.get(i)? == &b'\\' {
            (1 + s[i + 1..].chars().next()?.len_utf8(), true)
        } else {
            let c = s[i..].chars().next()?;
            (c.len_utf8(), !ws(c) && c != '~')
        };
        i += ul;
        if ok && b[i..].starts_with(&b"~~"[..n]) && b.get(i + n) != Some(&b'~') {
            return Some((i + n, n, i));
        }
    }
}

/// `<scheme:...>` or `<email>`: (length, text, href).
fn autolink(s: &str) -> Option<(usize, &str, String)> {
    let t = s.strip_prefix('<')?;
    let sl = t
        .bytes()
        .take_while(|c| c.is_ascii_alphanumeric() || b"+.-".contains(c))
        .count();
    if t.as_bytes().first()?.is_ascii_alphabetic()
        && (2..=32).contains(&sl)
        && t[sl..].starts_with(':')
    {
        let rest = &t[sl + 1..];
        let e = rest
            .find(|c: char| ws(c) || (c as u32) < 0x20 || c == '<' || c == '>')
            .unwrap_or(rest.len());
        if rest[e..].starts_with('>') {
            let text = &t[..sl + 1 + e];
            return Some((text.len() + 2, text, text.to_string()));
        }
    }
    let l = t
        .bytes()
        .take_while(|&c| email_char(c) || c == b'^')
        .count();
    let e = t.find('>')?;
    let dom = t.get(l + 1..e)?;
    let label_ok = |x: &str| {
        (1..=63).contains(&x.len())
            && x.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            && !x.starts_with('-')
            && !x.ends_with('-')
    };
    (l > 0
        && t.as_bytes()[l] == b'@'
        && dom.split('.').count() >= 2
        && dom.split('.').all(label_ok))
    .then(|| (e + 2, &t[..e], format!("mailto:{}", &t[..e])))
}

/// gfm's trailing-punctuation trim of a bare URL, one pass (`_backpedal`).
fn backpedal(u: &str) -> Option<&str> {
    const SP: &[u8] = b"?!.,:;*_'\"~()&";
    const PU: &[u8] = b"?!.,:;*_'\"~)";
    let b = u.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !charge(1) {
            return None;
        }
        let c = b[i];
        if !SP.contains(&c) {
            i += b[i..].iter().take_while(|c| !SP.contains(c)).count();
        } else if c == b'(' {
            match u[i + 1..].find(')') {
                Some(j) => i += j + 2,
                None => break,
            }
        } else if c == b'&' {
            let t = &u[i + 1..];
            if t.strip_suffix(';')
                .is_some_and(|t| !t.is_empty() && t.bytes().all(|c| c.is_ascii_alphanumeric()))
            {
                break;
            }
            i += 1;
        } else {
            let j = i + b[i..].iter().take_while(|c| PU.contains(c)).count();
            if j < b.len() {
                i = j;
            } else {
                i = j - 1;
                break;
            }
        }
    }
    Some(&u[..i])
}

/// gfm bare URL or email at the start of `s`: (length, text, href).
/// `end`: where the next whitespace or `<` is.
fn url(s: &str, end: usize) -> Option<(usize, &str, String)> {
    let b = s.as_bytes();
    let pre = ["https://", "http://", "ftp://"]
        .iter()
        .find(|p| starts_ci(s, p))
        .map(|p| p.len());
    let www = s.starts_with("www.");
    if let Some(n) = pre.or(www.then_some(4))
        && b.get(n)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'-')
    {
        let mut u = &s[..end];
        loop {
            let v = backpedal(u)?;
            if v.len() == u.len() {
                break;
            }
            u = v;
        }
        let href = if pre.is_none() {
            format!("http://{u}")
        } else {
            u.to_string()
        };
        return (!u.is_empty()).then_some((u.len(), u, href));
    }
    // email: [A-Za-z0-9._+-]+@[a-zA-Z0-9-_]+(?:\.[a-zA-Z0-9-_]*[a-zA-Z0-9])+(?![-_])
    let dch = |c: &u8| c.is_ascii_alphanumeric() || *c == b'-' || *c == b'_';
    let l = s
        .bytes()
        .take_while(|c| c.is_ascii_alphanumeric() || b"._+-".contains(c))
        .count();
    if l == 0 || b.get(l) != Some(&b'@') {
        return None;
    }
    let mut i = l + 1 + b[l + 1..].iter().take_while(|c| dch(c)).count();
    if i == l + 1 {
        return None;
    }
    let mut ends = vec![];
    while b.get(i) == Some(&b'.') {
        let r = b[i + 1..].iter().take_while(|c| dch(c)).count();
        ends.extend(
            (0..r)
                .filter(|k| b[i + 1 + k].is_ascii_alphanumeric())
                .map(|k| i + 2 + k),
        );
        if r == 0 || !b[i + r].is_ascii_alphanumeric() {
            break;
        }
        i += 1 + r;
    }
    let e = *ends
        .iter()
        .rev()
        .find(|&&e| !matches!(b.get(e), Some(b'-' | b'_')))?;
    Some((e, &s[..e], format!("mailto:{}", &s[..e])))
}

/// marked's inline `tag` (comment, closing or opening tag, `<?..?>`, `<!X ..>`, CDATA).
fn inline_tag(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    if let Some(t) = s.strip_prefix("<!--") {
        return if t.starts_with('>') {
            Some(5)
        } else if t.starts_with("->") {
            Some(6)
        } else {
            t.find("-->").map(|i| 7 + i)
        };
    }
    if let Some(t) = s.strip_prefix("</") {
        if !t.as_bytes().first()?.is_ascii_alphabetic() {
            return None;
        }
        let n = t
            .bytes()
            .take_while(|&c| is_word(c) || c == b':' || c == b'-')
            .count();
        let w = wsl(&t[n..]);
        return t[n + w..].starts_with('>').then_some(2 + n + w + 1);
    }
    if let Some(t) = s.strip_prefix("<?") {
        return t.find("?>").map(|i| i + 4);
    }
    if let Some(t) = s.strip_prefix("<![CDATA[") {
        return t.find("]]>").map(|i| i + 12);
    }
    if let Some(t) = s.strip_prefix("<!") {
        let n = t.bytes().take_while(u8::is_ascii_alphabetic).count();
        if n == 0 || !t[n..].starts_with(ws) {
            return None;
        }
        return t[n..].find('>').map(|i| 2 + n + i + 1);
    }
    if !b.get(1)?.is_ascii_alphabetic() {
        return None;
    }
    let mut i = 1 + s[1..]
        .bytes()
        .take_while(|&c| is_word(c) || c == b'-')
        .count();
    loop {
        let j = i + wsl(&s[i..]);
        if s[j..].starts_with("/>") {
            return Some(j + 2);
        }
        if s[j..].starts_with('>') {
            return Some(j + 1);
        }
        // attribute
        let w = wsl(&s[i..]);
        let a = i + w;
        if w == 0
            || !b
                .get(a)
                .is_some_and(|&c| c.is_ascii_alphabetic() || c == b':' || c == b'_')
        {
            return None;
        }
        i = a + s[a..]
            .bytes()
            .take_while(|&c| is_word(c) || b".:-".contains(&c))
            .count();
        let k = i + wsl(&s[i..]);
        if s[k..].starts_with('=') {
            let v0 = k + 1 + wsl(&s[k + 1..]);
            let v = &s[v0..];
            let n = match v.as_bytes().first() {
                Some(&q @ (b'"' | b'\'')) => v[1..].find(q as char).map(|e| e + 2),
                _ => Some(
                    v.bytes()
                        .take_while(|c| !c.is_ascii_whitespace() && !b"\"'=<>`".contains(c))
                        .count(),
                )
                .filter(|&n| n > 0),
            };
            if let Some(n) = n {
                i = v0 + n;
            }
        }
    }
}

/// The `]` that ends a link label starting at `from` (marked's `_inlineLabel`).
fn label_end(s: &str, from: usize) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = from;
    loop {
        if !charge(1) {
            return None;
        }
        match *b.get(i)? {
            b']' => return Some(i),
            b'[' => {
                i += 1;
                loop {
                    match *b.get(i)? {
                        b'\\' => i += 2,
                        b']' => break,
                        b'[' => return None,
                        _ => i += 1,
                    }
                }
                i += 1;
            }
            b'\\' => i += 1 + s.get(i + 1..)?.chars().next()?.len_utf8(),
            b'`' => {
                let r = run_len(&b[i..], b'`');
                match b[i + r..].iter().position(|&c| c == b'`') {
                    Some(k) => i += r + k + run_len(&b[i + r + k..], b'`'),
                    None if r >= 2 => i += r,
                    None => return None,
                }
            }
            _ => i += 1,
        }
    }
}

/// `[ref]` (no brackets inside, not blank): the length after `[`, through `]`.
fn ref_end(t: &str) -> Option<usize> {
    let b = t.as_bytes();
    if t.trim_start_matches(ws).starts_with(']') {
        return None;
    }
    let mut i = 0;
    loop {
        match *b.get(i)? {
            b']' if i > 0 => return Some(i + 1),
            b'[' | b']' => return None,
            b'\\' => i += 1 + t.get(i + 1..)?.chars().next()?.len_utf8(),
            _ => i += 1,
        }
    }
}

struct Link {
    len: usize,
    text: String,
    href: String,
    title: String,
}

/// `"…"`, `'…'` or `(…)` link title: its length.
fn title_len(t: &str) -> Option<usize> {
    let close = match t.as_bytes().first()? {
        b'"' => b'"',
        b'\'' => b'\'',
        b'(' => b')',
        _ => return None,
    };
    let b = t.as_bytes();
    let mut i = 1;
    loop {
        if !charge(1) {
            return None;
        }
        match *b.get(i)? {
            b'\\' => i += 1 + (b.get(i + 1) == Some(&close)) as usize,
            c if c == close => return Some(i + 1),
            _ => i += 1,
        }
    }
}

/// marked's inline link / image `[text](href "title")`.
fn link(s: &str) -> Option<Link> {
    let o = s.starts_with('!') as usize;
    let le = label_end(s, o + 1)?;
    if s.as_bytes().get(le + 1) != Some(&b'(') {
        return None;
    }
    let label = &s[o + 1..le];
    let h0 = le + 2 + wsl(&s[le + 2..]);
    // after the href: optional title, then `\s*\)`: (end, title range)
    let tail = |e: usize| -> Option<(usize, Option<(usize, usize)>)> {
        if !charge(1) {
            return None;
        }
        let st = |i: usize| i + lead_sp(&s[i..]);
        let mut i = st(e);
        if s[i..].starts_with('\n') {
            i = st(i + 1);
        }
        if let Some(n) = title_len(&s[i..]) {
            let k = i + n + wsl(&s[i + n..]);
            if s[k..].starts_with(')') {
                return Some((k + 1, Some((i, i + n))));
            }
        }
        let k = e + wsl(&s[e..]);
        s[k..].starts_with(')').then_some((k + 1, None))
    };
    let mut found = None;
    if s[h0..].starts_with('<') {
        let b = s.as_bytes();
        let mut i = h0 + 1;
        let end = loop {
            match b.get(i) {
                Some(b'\\') => match s[i + 1..].chars().next() {
                    Some(c) if c != '\n' => i += 1 + c.len_utf8(),
                    _ => break None,
                },
                Some(b'\n' | b'<') | None => break None,
                Some(b'>') => break (i > h0 + 1).then_some(i + 1),
                Some(_) => i += s[i..].chars().next()?.len_utf8(),
            }
        };
        found = end.and_then(|e| tail(e).map(|t| (e, t)));
    }
    if found.is_none() {
        let run = &s[h0..];
        let rl = run
            .find(|c: char| c == ' ' || c == '\t' || c == '\n' || (c as u32) < 0x20)
            .unwrap_or(run.len());
        if !charge(rl / 8) {
            return None;
        }
        let cands = std::iter::once(rl).chain(
            run[..rl]
                .char_indices()
                .rev()
                .filter(|(_, c)| "\"'()".contains(*c))
                .map(|(i, _)| i),
        );
        for e in cands {
            if let Some(t) = tail(h0 + e) {
                found = Some((h0 + e, t));
                break;
            }
        }
    }
    let (e, (mut len, title)) = found?;
    let mut cap2 = &s[h0..e];
    let mut title = title.map_or("", |(a, b)| &s[a + 1..b - 1]);
    let trimmed = cap2.trim();
    if trimmed.starts_with('<') {
        let inner = trimmed.strip_suffix('>')?;
        if (inner.len() - inner.trim_end_matches('\\').len()) % 2 == 1 {
            return None;
        }
    } else {
        // marked's findClosingBracket: the first unbalanced ')' ends the link
        let b = cap2.as_bytes();
        let (mut level, mut i, mut close) = (0i64, 0, None);
        if cap2.contains(')') {
            while i < b.len() {
                match b[i] {
                    b'\\' => i += 1,
                    b'(' => level += 1,
                    b')' => {
                        level -= 1;
                        if level < 0 {
                            close = Some(i);
                            break;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            if close.is_none() && level > 0 {
                return None;
            }
        }
        if let Some(i) = close {
            let n = 4 + o + label.len() + i;
            cap2 = &cap2[..i];
            len = cut(s, n).trim_end().len();
            title = "";
        }
    }
    let mut href = cap2.trim();
    if href.starts_with('<') {
        href = href.get(1..href.len().saturating_sub(1)).unwrap_or("");
    }
    Some(Link {
        len,
        text: label.replace("\\[", "[").replace("\\]", "]"),
        href: unescape(href),
        title: unescape(title),
    })
}

fn open_a(o: &mut String, href: &str, title: &str) {
    o.push_str("<a href=\"");
    esc_into(o, safe(href));
    o.push('"');
    if !title.is_empty() {
        o.push_str(" title=\"");
        esc_into(o, title);
        o.push('"');
    }
    o.push_str(" target=\"_blank\" rel=\"noopener noreferrer\">");
}

/// A link or image (shown as a link to it) with its text.
fn link_html(
    o: &mut String,
    cx: &mut Cx,
    depth: usize,
    image: bool,
    text: &str,
    href: &str,
    title: &str,
) {
    open_a(o, href, if image { "" } else { title });
    cx.in_link = true;
    if image {
        esc_into(o, if text.is_empty() { href } else { text });
    } else {
        inline(o, text, cx, depth + 1);
    }
    cx.in_link = false;
    o.push_str("</a>");
}

/// marked's `inlineText` with gfm + `breaks`: the length of plain text at the start of `s`.
fn text_len(s: &str, at: &[bool]) -> usize {
    let b = s.as_bytes();
    let mut k = if b[0] == b'`' || b[0] == b'~' {
        b.iter().take_while(|&&c| c == b'`' || c == b'~').count()
    } else {
        s.chars().next().map_or(1, char::len_utf8)
    };
    if spaces_nl(&s[k..]) || at[k] {
        return k;
    }
    loop {
        let t = &s[k..];
        let Some(c) = t.chars().next() else { return k };
        if b"\\<![`*~_".contains(&b[k])
            || spaces_nl(t)
            || ["http://", "https://", "ftp://"]
                .iter()
                .any(|p| starts_ci(t, p))
            || t.starts_with("www.")
        {
            return k;
        }
        let n = k + c.len_utf8();
        if (c != ' ' && spaces_nl(&s[n..])) || (!email_char(b[k]) && at[n]) {
            return n;
        }
        k = n;
    }
}

/// marked's `inlineTokens` + renderer for one span of text.
fn inline(o: &mut String, src: &str, cx: &mut Cx, depth: usize) {
    if depth > MAX_DEPTH {
        esc_text(o, src);
        return;
    }
    let m = mask(src, cx);
    let at = email_reach(src);
    // for bare URLs: the next whitespace or `<` from each offset
    let mut stops: Option<Vec<usize>> = None;
    let mut rs: [Option<Runs>; 2] = [None, None];
    let (mut p, mut prev, mut keep) = (0, Prev::None, false);
    while p < src.len() {
        if !keep {
            prev = Prev::None;
        }
        keep = false;
        let s = &src[p..];
        let b = s.as_bytes();
        if b[0] == b'\\'
            && b.get(1)
                .is_some_and(|c| b"!\"#$%&'()*+,-./:;<=>?@[]\\^_`{|}~".contains(c))
        {
            esc_text(o, &s[1..2]);
            p += 2;
            continue;
        }
        if b[0] == b'<'
            && let Some(n) = inline_tag(s)
        {
            let t = &s[..n];
            if !cx.in_link && starts_ci(t, "<a ") {
                cx.in_link = true;
            } else if cx.in_link && starts_ci(t, "</a>") {
                cx.in_link = false;
            }
            esc_into(o, t);
            p += n;
            continue;
        }
        if b[0] == b'[' || s.starts_with("![") {
            let image = s.starts_with('!');
            if let Some(l) = link(s) {
                link_html(o, cx, depth, image, &l.text, &l.href, &l.title);
                p += l.len;
                continue;
            }
            if let Some((n, text, r)) = ref_link(s) {
                let key = label_key(r);
                match cx.links.iter().find(|l| l.0 == key).cloned() {
                    Some((_, href, title)) => {
                        let text = text.replace("\\[", "[").replace("\\]", "]");
                        link_html(o, cx, depth, image, &text, &href, &title);
                        p += n;
                    }
                    None => {
                        esc_text(o, &s[..1]);
                        p += 1;
                    }
                }
                continue;
            }
        }
        if b[0] == b'*' || b[0] == b'_' {
            let k = (b[0] == b'_') as usize;
            let r = rs[k].get_or_insert_with(|| runs(&m, b[0]));
            if let Some((end, strong, a, z)) = em_strong(src, p, &m, prev, r) {
                let tag = if strong { "strong" } else { "em" };
                o.push_str(&format!("<{tag}>"));
                inline(o, &src[a..z], cx, depth + 1);
                o.push_str(&format!("</{tag}>"));
                p = end;
                continue;
            }
        }
        if b[0] == b'`'
            && let Some((n, t)) = codespan(s)
        {
            o.push_str("<code>");
            esc_into(o, &t);
            o.push_str("</code>");
            p += n;
            continue;
        }
        if let Some(n) = br(s) {
            o.push_str("<br>");
            p += n;
            continue;
        }
        if b[0] == b'~'
            && let Some((n, a, z)) = del(s)
        {
            o.push_str("<del>");
            inline(o, &s[a..z], cx, depth + 1);
            o.push_str("</del>");
            p += n;
            continue;
        }
        let auto = if b[0] == b'<' { autolink(s) } else { None };
        let mut bare = || {
            let stops = stops.get_or_insert_with(|| {
                let mut v = vec![src.len(); src.len() + 1];
                for (i, c) in src.char_indices().rev() {
                    v[i] = if ws(c) || c == '<' {
                        i
                    } else {
                        v[i + c.len_utf8()]
                    };
                }
                v
            });
            url(s, stops[p] - p)
        };
        if let Some((n, text, href)) = auto.or_else(|| if cx.in_link { None } else { bare() }) {
            open_a(o, &href, "");
            esc_text(o, text);
            o.push_str("</a>");
            p += n;
            continue;
        }
        let n = text_len(s, &at[p..]);
        esc_text(o, &s[..n]);
        if let Some(c) = s[..n].chars().next_back()
            && c != '_'
        {
            prev = if (c as u32) > 0xFFFF {
                Prev::Other
            } else {
                Prev::Char(c)
            };
        }
        keep = true;
        p += n;
    }
}

/// Markdown to sanitised HTML.
pub fn render(text: &str) -> String {
    let src = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut bs = vec![];
    blocks(&src, true, 0, &mut bs, false);
    let mut o = String::with_capacity(src.len() * 2);
    STEPS.with(|s| s.set(BUDGET));
    let mut cx = Cx {
        in_link: false,
        links: vec![],
    };
    collect_defs(&bs, &mut cx.links);
    render_blocks(&mut o, &bs, true, &mut cx, "");
    o
}

thread_local! {
    static CACHE: RefCell<HashMap<String, std::rc::Rc<str>>> = RefCell::new(HashMap::new());
}

/// Cached [`render`] (chat re-renders often; at most 500 entries).
pub fn md(text: &str) -> std::rc::Rc<str> {
    CACHE.with(|c| {
        if let Some(h) = c.borrow().get(text) {
            return h.clone();
        }
        let h: std::rc::Rc<str> = render(text).into();
        let mut c = c.borrow_mut();
        if c.len() > 500 {
            c.clear();
        }
        c.insert(text.to_string(), h.clone());
        h
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every href is either "#" or starts with a safe scheme (port of `test/md.test.ts`).
    fn only_safe_hrefs(h: &str) -> bool {
        h.match_indices("href=\"").all(|(i, _)| {
            let v = &h[i + 6..];
            v.starts_with("#\"")
                || v.starts_with("http")
                || v.starts_with("mailto:")
                || v.starts_with('/')
        })
    }

    #[test]
    fn links_and_image_links_keep_only_safe_schemes() {
        for t in [
            "[x](javascript:alert(1))",
            "![x](javascript:alert(1))",
            "![x](data:text/html,<script>1</script>)",
            "[x](JaVaScRiPt:1)",
        ] {
            let h = md(t);
            assert!(
                h.match_indices("href=\"")
                    .all(|(i, _)| h[i + 6..].starts_with("#\"")),
                "{t} -> {h}"
            );
        }
        assert!(
            md("![pic](https://example.org/a.png)").contains("href=\"https://example.org/a.png\"")
        );
        assert!(!md("<img src=x onerror=alert(1)>").contains("<img"));
    }

    #[test]
    fn protocol_relative_and_html() {
        assert!(!render("[x](//evil.example/a)").contains("href=\"//"));
        let h = render("hi <script>alert(1)</script> <b>b</b>");
        assert!(!h.contains("<script") && !h.contains("<b>"));
        assert!(h.contains("&lt;script&gt;"));
        let block = render("<div onclick=x>\nhello\n</div>");
        assert!(!block.contains("<div"));
    }

    /// Cases where the output differs from marked + md.ts on purpose or by a known gap
    /// (index into tests/md/fixture.json, reason).
    const KNOWN: &[(usize, &str)] = &[];

    /// Parity with the TS baseline (marked 16.4.2 + md.ts) on the corpus in tests/md:
    /// byte-identical HTML.
    #[test]
    fn marked_parity() {
        let f = crate::json::parse(include_str!("../tests/md/fixture.json")).unwrap();
        let cases = f.as_array().unwrap();
        let mut bad = vec![];
        for (i, c) in cases.iter().enumerate() {
            let (md, want) = (c["md"].as_str().unwrap(), c["html"].as_str().unwrap());
            let got = render(md);
            if got != want && !KNOWN.iter().any(|k| k.0 == i) {
                bad.push(format!("#{i} {md:?}\n  want {want:?}\n  got  {got:?}"));
            }
        }
        let n = cases.len();
        println!(
            "md parity: {}/{n} identical, {} known differences",
            n - bad.len() - KNOWN.len(),
            KNOWN.len()
        );
        assert!(
            bad.is_empty(),
            "{} unexpected differences:\n{}",
            bad.len(),
            bad.join("\n")
        );
    }

    /// Every tag is one the renderer emits, with only its own attributes, quoted, and every
    /// href is "#" or a safe scheme.
    fn well_formed(h: &str) -> Result<(), String> {
        const TAGS: &[&str] = &[
            "p",
            "br",
            "a",
            "em",
            "strong",
            "del",
            "code",
            "pre",
            "blockquote",
            "ul",
            "ol",
            "li",
            "h1",
            "h2",
            "h3",
            "h4",
            "h5",
            "h6",
            "hr",
            "input",
            "div",
            "table",
            "thead",
            "tbody",
            "tr",
            "th",
            "td",
        ];
        const ATTRS: &[&str] = &[
            "href", "title", "target", "rel", "class", "style", "start", "checked", "disabled",
            "type",
        ];
        let mut rest = h;
        while let Some(i) = rest.find('<') {
            let t = &rest[i + 1..];
            let t = t.strip_prefix('/').unwrap_or(t);
            let n = t.bytes().take_while(u8::is_ascii_alphanumeric).count();
            if !TAGS.contains(&&t[..n]) {
                return Err(format!("tag {:?}", &t[..n.max(8).min(t.len())]));
            }
            let mut a = &t[n..];
            loop {
                a = a.trim_start_matches(' ');
                if let Some(r) = a.strip_prefix('>') {
                    rest = r;
                    break;
                }
                let k = a.bytes().take_while(|c| c.is_ascii_lowercase()).count();
                if !ATTRS.contains(&&a[..k]) {
                    return Err(format!("attribute {:?}", &a[..k.max(8).min(a.len())]));
                }
                let v = a[k..].strip_prefix("=\"").ok_or("unquoted")?;
                let e = v.find('"').ok_or("open quote")?;
                let val = &v[..e];
                if val.contains(['<', '>']) {
                    return Err(format!("raw <> in {val:?}"));
                }
                if &a[..k] == "href" {
                    let l = val.to_ascii_lowercase();
                    let ok = val == "#"
                        || l.starts_with("http:")
                        || l.starts_with("https:")
                        || l.starts_with("mailto:")
                        || val.starts_with('#')
                        || (val.starts_with('/') && !val[1..].starts_with(['/', '\\']));
                    if !ok {
                        return Err(format!("href {val:?}"));
                    }
                }
                a = &v[e + 1..];
            }
        }
        Ok(())
    }

    #[test]
    fn xss() {
        let cases = [
            "[x](javascript:alert(1))",
            "[x](JaVaScRiPt:alert(1))",
            "[x](vbscript:msgbox(1))",
            "[x](data:text/html,<script>alert(1)</script>)",
            "[x](&#106;avascript:alert(1))",
            "[x](&#x6A;avascript:alert(1))",
            "[x](java&#115;cript:alert(1))",
            "[x](java\\script:alert(1))",
            "[x]( javascript:alert(1))",
            "[x](<javascript:alert(1)>)",
            "[x](\njavascript:alert(1))",
            "[x](//evil.example/a)",
            "[x](/\\evil.example/a)",
            "[x](\\\\evil.example)",
            "<javascript:alert(1)>",
            "<vbscript:x> <data:text/html,x>",
            "[x][r]\n\n[r]: javascript:alert(1)",
            "[r]\n\n[r]: <//evil.example> \"t\\\" onclick=\\\"x\"",
            "![x](javascript:alert(1))",
            "![x\" onerror=\"alert(1)](https://a.b/i.png)",
            "![](javascript:alert(1)\" onerror=\"alert(1))",
            "[x](https://a.b \"t\\\" onmouseover=\\\"alert(1)\")",
            "[x](https://a.b\" onmouseover=\"alert(1))",
            "[x](https://a.b 'it\\'s \"q\" <b>')",
            "[x](https://a.b (\"><img src=x onerror=alert(1)>))",
            "```js\" onmouseover=\"alert(1)\ncode\n```",
            "```<img/src=x/onerror=alert(1)>\nx\n```",
            "[[x](javascript:1)](https://ok.example)",
            "[a](https://ok.example)](javascript:1)",
            "[a [b](javascript:1) c](https://ok.example)",
            "[a](<https://ok.example\" onclick=\"x>)",
            "<img src=x onerror=alert(1)>",
            "<svg onload=alert(1)>",
            "<a href=\"javascript:alert(1)\">x</a> www.x.org",
            "<pre><img src=x onerror=alert(1)// a & b \" ' c</pre>",
            "<code><<img src=x onerror=alert(1)//",
            "<script>alert(1)</script>",
            "<div onclick=x>\nhello\n</div>",
            "<!-- --><img src=x onerror=alert(1)>",
            "www.x.org\"onmouseover=\"alert(1) https://x.org/\"><script>alert(1)</script>",
            "x@y.org\"onclick=\"a",
            "| a |\n|---|\n| <img src=x onerror=alert(1)> |",
            "- [x] <b onclick=x>t</b>",
            "&lt;script&gt; &#60;script&#62; &#x3C;img src=x onerror=alert(1)&#x3E;",
        ];
        for t in cases {
            let h = render(t);
            assert_eq!(well_formed(&h), Ok(()), "{t:?} -> {h}");
        }
        // the parity corpus is well formed too
        let f = crate::json::parse(include_str!("../tests/md/fixture.json")).unwrap();
        for c in f.as_array().unwrap() {
            let h = render(c["md"].as_str().unwrap());
            assert_eq!(well_formed(&h), Ok(()), "{h}");
        }
    }

    /// Deep nesting and pathological emphasis finish fast (native, unoptimised test build).
    /// The slowest case takes about 120 ms on an idle machine and up to 250 ms under load; a
    /// quadratic blowup on these inputs takes seconds, so 1 s still catches it.
    #[test]
    fn bounded_work() {
        let cases = [
            "> ".repeat(10_000) + "x",
            ">".repeat(10_000),
            "* ".repeat(10_000) + "x",
            "- ".repeat(10_000) + "x",
            (0..2_000)
                .map(|i| format!("{}* x\n", "  ".repeat(i % 30)))
                .collect(),
            "*a **b".repeat(5_000),
            "_a __b".repeat(5_000),
            "**a *b ".repeat(5_000),
            "*".repeat(20_000),
            "[".repeat(10_000) + &"]".repeat(10_000),
            "[`".repeat(10_000),
            "[x](".repeat(10_000),
            "[](\"".repeat(10_000),
            "``a`".repeat(10_000),
            "~~a ".repeat(10_000),
            "<a".repeat(10_000),
            "a\n".repeat(10_000),
            "- a\n  b\n".repeat(3_000),
            "| a |\n|---|\n".repeat(2_000),
            "https://x.org/(".repeat(5_000),
            "a@b.".repeat(10_000),
        ];
        for t in &cases {
            let start = std::time::Instant::now();
            let h = render(t);
            let ms = start.elapsed().as_millis();
            assert!(ms < 1000, "{ms} ms for {:?}…", &t[..20]);
            assert!(well_formed(&h).is_ok(), "{:?}…", &t[..20]);
        }
    }

    #[test]
    fn gfm_features() {
        assert_eq!(render("a\nb"), "<p>a<br>b</p>\n");
        let t = render("| a | b |\n|:-|-:|\n| 1 | 2 |");
        assert!(t.starts_with("<div class=\"tbl\"><table><thead><tr><th style=\"text-align:left\">a</th><th style=\"text-align:right\">b</th></tr></thead><tbody><tr><td style=\"text-align:left\">1</td>"), "{t}");
        assert!(render("~~x~~").contains("<del>x</del>"));
        assert!(
            render("- [x] done")
                .contains("<input checked=\"\" disabled=\"\" type=\"checkbox\"> done")
        );
        let l = render("see https://example.org/a_b. and www.x.org");
        assert!(l.contains("<a href=\"https://example.org/a_b\" target=\"_blank\" rel=\"noopener noreferrer\">https://example.org/a_b</a>."), "{l}");
        assert!(l.contains("href=\"http://www.x.org\""));
        assert!(only_safe_hrefs(&l));
        assert!(render("[t](https://a.b \"ti\")").contains("title=\"ti\""));
        assert!(
            render("```js\nx<1\n```")
                .contains("<pre><code class=\"language-js\">x&lt;1\n</code></pre>")
        );
        assert!(render("`a<b`").contains("<code>a&lt;b</code>"));
    }
}
