//! Converts between markdown text and styled lines. No GTK in here.
//!
//! Anything this module does not understand is kept as literal text, and lines
//! that were not edited are written back exactly as they were read (see
//! [`Sources`]).

use std::borrow::Borrow;
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Default, Debug)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Kind {
    Plain,
    Bullet,
    Number(u32),
    Check(bool),
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Line {
    pub kind: Kind,
    /// How deep a list item is nested, up to [`MAX_LEVEL`].
    pub level: u8,
    pub spans: Vec<Span>,
}

impl Line {
    pub fn text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }
}

/// The original source of every line of a loaded file, keyed by its meaning.
pub type Sources = HashMap<Line, String>;

/// Items nested deeper than this are kept as literal text.
pub const MAX_LEVEL: u8 = 8;

/// Longest title taken from a note's text, in characters.
const MAX_TITLE: usize = 100;

/// The heading at the top of a file, which holds the note's title.
#[derive(Clone, PartialEq, Debug)]
pub struct Header {
    pub title: String,
    /// The heading as it is in the file, with the blank line after it, if any.
    source: String,
}

impl Header {
    /// A heading for a new title. Keeps the spacing of the one it replaces.
    pub fn new(title: &str, old: Option<&Header>) -> Self {
        let gap = if old.is_none_or(|old| old.source.ends_with("\n\n")) { "\n" } else { "" };
        let source = format!("# {}\n{gap}", write_inline(&literal(title)));
        Self { title: title.into(), source }
    }
}

/// Splits a file into its heading and the text below.
pub fn split_header(text: &str) -> (Option<Header>, String) {
    let text = text.replace("\r\n", "\n");
    let (first, rest) = text.split_once('\n').unwrap_or((&text, ""));
    let title: String = first
        .strip_prefix("# ")
        .map(|title| parse_inline(title).iter().map(|span| span.text.as_str()).collect())
        .unwrap_or_default();
    if title.trim().is_empty() {
        return (None, text);
    }
    let (gap, body) = rest.strip_prefix('\n').map_or(("", rest), |body| ("\n", body));
    let source = format!("{first}\n{gap}");
    (Some(Header { title: title.trim().into(), source }), body.into())
}

/// The reverse of [`split_header`].
pub fn join_header(header: Option<&Header>, body: &str) -> String {
    let Some(Header { source, .. }) = header else { return body.into() };
    if body.is_empty() {
        return format!("{}\n", source.trim_end_matches('\n'));
    }
    // A blank line right below the heading counts as part of it, so a text
    // that starts with one needs another.
    let gap = if body.starts_with('\n') && !source.ends_with("\n\n") { "\n" } else { "" };
    format!("{source}{gap}{body}")
}

/// A title made from a line of text, or None if it is blank.
pub fn title_from(line: &Line) -> Option<String> {
    let start: String = line.text().trim().chars().take(MAX_TITLE).collect();
    (!start.is_empty()).then(|| start.trim_end().into())
}

pub fn parse(source: &str) -> (Vec<Line>, Sources) {
    let source = source.replace("\r\n", "\n");
    let source = source.strip_suffix('\n').unwrap_or(&source);
    let raw: Vec<&str> = source.split('\n').collect();
    let fenced = fences(&raw);
    let mut sources = Sources::new();
    let mut nesting = Nesting::default();
    let mut lines = Vec::with_capacity(raw.len());
    for (i, text) in raw.iter().enumerate() {
        let line = if fenced[i] {
            nesting.pass(text);
            Line { kind: Kind::Plain, level: 0, spans: literal(text) }
        } else {
            let (kind, level, content) = nesting.read(text);
            Line { kind, level, spans: parse_inline(content) }
        };
        if !fenced[i] {
            sources.insert(line.clone(), text.to_string());
        }
        lines.push(line);
    }
    (lines, sources)
}

pub fn serialize(lines: &[impl Borrow<Line>], sources: &Sources) -> String {
    let texts: Vec<String> = lines.iter().map(|line| line.borrow().text()).collect();
    let fenced = fences(&texts.iter().map(String::as_str).collect::<Vec<_>>());
    let mut out = String::new();
    let mut nesting = Nesting::default();
    for (i, line) in lines.iter().map(Borrow::borrow).enumerate() {
        if fenced[i] && line.kind == Kind::Plain {
            nesting.pass(&texts[i]);
            out.push_str(&texts[i]);
        } else if let Some((source, after)) = sources.get(line).and_then(|source| {
            // The same indentation can mean something else below another line.
            let mut after = nesting.clone();
            let (kind, level, _) = after.read(source);
            ((kind, level) == (line.kind, line.level)).then_some((source, after))
        }) {
            nesting = after;
            out.push_str(source);
        } else {
            let mark = match line.kind {
                Kind::Plain => String::new(),
                Kind::Bullet => "- ".into(),
                Kind::Number(n) => format!("{n}. "),
                Kind::Check(done) => if done { "- [x] " } else { "- [ ] " }.into(),
            };
            let indent = " ".repeat(nesting.indent(line.level));
            let text = format!("{indent}{mark}{}", write_inline(&line.spans));
            nesting.read(&text);
            out.push_str(&text);
        }
        out.push('\n');
    }
    if out.trim().is_empty() { String::new() } else { out }
}

/// Works out how deep list items are nested, line by line.
#[derive(Clone, Default)]
struct Nesting {
    /// The column where the text of each open item starts, outermost first.
    /// Items further in than that are nested in it.
    columns: Vec<usize>,
}

impl Nesting {
    /// Splits a line into its kind, level and content.
    fn read<'a>(&mut self, text: &'a str) -> (Kind, u8, &'a str) {
        let item = text.trim_start_matches([' ', '\t']);
        let indent = text[..text.len() - item.len()].chars().fold(0, |column, c| {
            if c == '\t' { (column / 4 + 1) * 4 } else { column + 1 }
        });
        let (kind, content) = parse_prefix(item);
        let level = self.columns.iter().take_while(|column| **column <= indent).count();
        let parent = level.checked_sub(1).map_or(0, |parent| self.columns[parent]);
        // Markdown takes text that is indented any further for code.
        if kind == Kind::Plain || indent - parent > 3 || level > MAX_LEVEL.into() {
            self.pass(text);
            return (Kind::Plain, 0, text);
        }
        self.columns.truncate(level);
        let marker = item.find(' ').unwrap_or(item.len());
        let after = &item[marker..];
        let spaces = after.len() - after.trim_start_matches(' ').len();
        let gap = if spaces > 4 || spaces == after.len() { 1 } else { spaces };
        self.columns.push(indent + marker + gap);
        (kind, level as u8, content)
    }

    /// Skips a line that is not a list item.
    fn pass(&mut self, text: &str) {
        if ends_list(text) {
            self.columns.clear();
        }
    }

    /// The indentation for an item of this level.
    fn indent(&self, level: u8) -> usize {
        let parent = usize::from(level).min(self.columns.len()).checked_sub(1);
        parent.map_or(0, |parent| self.columns[parent])
    }
}

/// Whether nothing below this text, which is no list item, can be nested in an
/// item above it.
pub fn ends_list(text: &str) -> bool {
    !text.is_empty() && !text.starts_with([' ', '\t'])
}

/// The number of a nested item as letters: a to z, then aa and so on.
pub fn letters(mut n: u32) -> String {
    if n == 0 {
        return "0".into();
    }
    let mut out = Vec::new();
    while n > 0 {
        n -= 1;
        out.insert(0, char::from(b'a' + (n % 26) as u8));
        n /= 26;
    }
    out.into_iter().collect()
}

/// The reverse of [`letters`].
pub fn from_letters(text: &str) -> Option<u32> {
    if text == "0" {
        return Some(0);
    }
    let digit = |c: char| c.is_ascii_lowercase().then(|| c as u32 - 'a' as u32 + 1);
    let n = text.chars().try_fold(0u32, |n, c| n.checked_mul(26)?.checked_add(digit(c)?))?;
    (n > 0).then_some(n)
}

/// Marks lines that belong to a closed ``` or ~~~ code block, fences included.
pub fn fences(lines: &[&str]) -> Vec<bool> {
    let mut marks = vec![false; lines.len()];
    let mut open: Option<(usize, char, usize)> = None;
    for (i, line) in lines.iter().enumerate() {
        let text = line.trim_start_matches(' ');
        if line.len() - text.len() > 3 {
            continue;
        }
        let Some(c) = text.chars().next().filter(|c| matches!(c, '`' | '~')) else { continue };
        let n = text.chars().take_while(|x| *x == c).count();
        let rest = &text[n..];
        match open {
            None if n >= 3 && !(c == '`' && rest.contains('`')) => open = Some((i, c, n)),
            Some((start, fence, min)) if c == fence && n >= min && rest.trim().is_empty() => {
                marks[start..=i].fill(true);
                open = None;
            }
            _ => {}
        }
    }
    marks
}

/// Splits "12. text" into its number and the byte length of the prefix.
pub fn number_prefix(text: &str) -> Option<(u32, usize)> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 9 || !text[digits..].starts_with(". ") {
        return None;
    }
    let number: u32 = text[..digits].parse().ok()?;
    // Leading zeros would not survive renumbering.
    (number.to_string().len() == digits).then_some((number, digits + 2))
}

fn is_rule(text: &str) -> bool {
    let marks: Vec<char> = text.chars().filter(|c| *c != ' ').collect();
    marks.len() >= 3 && matches!(marks[0], '-' | '*' | '_') && marks.iter().all(|c| *c == marks[0])
}

fn parse_prefix(text: &str) -> (Kind, &str) {
    if !is_rule(text) {
        if let Some(item) = ["- ", "* ", "+ "].iter().find_map(|p| text.strip_prefix(p)) {
            for (mark, done) in [("[ ]", false), ("[x]", true), ("[X]", true)] {
                if let Some(rest) = item.strip_prefix(mark) {
                    if let Some(rest) = rest.strip_prefix(' ') {
                        return (Kind::Check(done), rest);
                    }
                    if rest.is_empty() {
                        return (Kind::Check(done), rest);
                    }
                }
            }
            return (Kind::Bullet, item);
        }
    }
    if let Some((n, len)) = number_prefix(text) {
        return (Kind::Number(n), &text[len..]);
    }
    (Kind::Plain, text)
}

fn literal(text: &str) -> Vec<Span> {
    if text.is_empty() {
        return Vec::new();
    }
    vec![Span { text: text.to_string(), style: Style::default() }]
}

fn to_spans(chars: &[(char, Style)]) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    for (c, style) in chars {
        match spans.last_mut() {
            Some(span) if span.style == *style => span.text.push(*c),
            _ => spans.push(Span { text: c.to_string(), style: *style }),
        }
    }
    spans
}

// ---- Inline parsing -------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Attr {
    Bold,
    Italic,
    Underline,
}

const ATTRS: [Attr; 3] = [Attr::Bold, Attr::Italic, Attr::Underline];
const TAGS: [(&str, Attr, bool); 6] = [
    ("<u>", Attr::Underline, true),
    ("</u>", Attr::Underline, false),
    ("<b>", Attr::Bold, true),
    ("</b>", Attr::Bold, false),
    ("<i>", Attr::Italic, true),
    ("</i>", Attr::Italic, false),
];

impl Style {
    fn get(self, attr: Attr) -> bool {
        match attr {
            Attr::Bold => self.bold,
            Attr::Italic => self.italic,
            Attr::Underline => self.underline,
        }
    }

    fn set(&mut self, attr: Attr, on: bool) {
        match attr {
            Attr::Bold => self.bold = on,
            Attr::Italic => self.italic = on,
            Attr::Underline => self.underline = on,
        }
    }
}

enum Token {
    Char(char),
    Tag { index: usize, matched: bool },
    Stars(usize),
}

struct Delimiter {
    token: usize,
    original: usize,
    left: usize,
    opens: bool,
    closes: bool,
}

fn tag_at(chars: &[char]) -> Option<usize> {
    TAGS.iter().position(|(tag, ..)| {
        chars.len() >= tag.len() && tag.chars().zip(chars).all(|(a, b)| a == *b)
    })
}

/// Length of the code span starting at `chars[0]`, backticks included.
fn code_span(chars: &[char]) -> Option<usize> {
    let run = |from: usize| chars[from..].iter().take_while(|c| **c == '`').count();
    let open = run(0);
    let mut i = open;
    while i < chars.len() {
        match run(i) {
            0 => i += 1,
            n if n == open => return Some(i + n),
            n => i += n,
        }
    }
    None
}

fn is_punctuation(c: char) -> bool {
    !c.is_alphanumeric() && !c.is_whitespace()
}

pub fn parse_inline(text: &str) -> Vec<Span> {
    if !text.contains(['*', '\\', '<']) {
        return literal(text);
    }
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut delimiters: Vec<Delimiter> = Vec::new();
    let mut open_tags: Vec<(usize, Attr)> = Vec::new();
    let mut ranges: Vec<(usize, usize, Attr)> = Vec::new();

    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && matches!(chars.get(i + 1), Some('*' | '\\' | '<' | '`')) {
            tokens.push(Token::Char(chars[i + 1]));
            i += 2;
        } else if c == '`' {
            let len = code_span(&chars[i..])
                .unwrap_or_else(|| chars[i..].iter().take_while(|c| **c == '`').count());
            tokens.extend(chars[i..i + len].iter().map(|c| Token::Char(*c)));
            i += len;
        } else if c == '*' {
            let n = chars[i..].iter().take_while(|c| **c == '*').count();
            let before = if i == 0 { ' ' } else { chars[i - 1] };
            let after = chars.get(i + n).copied().unwrap_or(' ');
            let edge = |c: char| c.is_whitespace() || is_punctuation(c);
            delimiters.push(Delimiter {
                token: tokens.len(),
                original: n,
                left: n,
                opens: !after.is_whitespace() && (!is_punctuation(after) || edge(before)),
                closes: !before.is_whitespace() && (!is_punctuation(before) || edge(after)),
            });
            tokens.push(Token::Stars(n));
            i += n;
        } else if let Some(index) = tag_at(&chars[i..]) {
            let (tag, attr, opening) = TAGS[index];
            let mut matched = false;
            if opening {
                open_tags.push((tokens.len(), attr));
            } else if let Some(at) = open_tags.iter().rposition(|(_, a)| *a == attr) {
                let (start, _) = open_tags.remove(at);
                if let Token::Tag { matched, .. } = &mut tokens[start] {
                    *matched = true;
                }
                ranges.push((start, tokens.len(), attr));
                matched = true;
            }
            tokens.push(Token::Tag { index, matched });
            i += tag.len();
        } else {
            tokens.push(Token::Char(c));
            i += 1;
        }
    }

    // CommonMark's emphasis matching, limited to '*'.
    let mut closer = 0;
    while closer < delimiters.len() {
        let opener = (0..closer).rev().find(|o| {
            let (o, c) = (&delimiters[*o], &delimiters[closer]);
            let odd = (o.closes || c.opens)
                && (o.original + c.original) % 3 == 0
                && (o.original % 3 != 0 || c.original % 3 != 0);
            c.closes && c.left > 0 && o.opens && o.left > 0 && !odd
        });
        let Some(opener) = opener else {
            closer += 1;
            continue;
        };
        let strong = delimiters[opener].left >= 2 && delimiters[closer].left >= 2;
        let used = if strong { 2 } else { 1 };
        let attr = if strong { Attr::Bold } else { Attr::Italic };
        ranges.push((delimiters[opener].token, delimiters[closer].token, attr));
        delimiters[opener].left -= used;
        delimiters[closer].left -= used;
        for skipped in &mut delimiters[opener + 1..closer] {
            skipped.opens = false;
        }
    }
    for d in &delimiters {
        tokens[d.token] = Token::Stars(d.left);
    }

    let mut styles = vec![Style::default(); tokens.len()];
    for (start, end, attr) in ranges {
        for style in &mut styles[start + 1..end] {
            style.set(attr, true);
        }
    }
    let mut out = Vec::new();
    for (token, style) in tokens.iter().zip(styles) {
        match token {
            Token::Char(c) => out.push((*c, style)),
            Token::Stars(n) => out.extend((0..*n).map(|_| ('*', style))),
            Token::Tag { matched: true, .. } => {}
            Token::Tag { index, .. } => out.extend(TAGS[*index].0.chars().map(|c| (c, style))),
        }
    }
    to_spans(&out)
}

// ---- Inline writing -------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Escape {
    None,
    OutsideCode,
    Everything,
}

fn write_inline(spans: &[Span]) -> String {
    let mut chars: Vec<(char, Style)> =
        spans.iter().flat_map(|s| s.text.chars().map(|c| (c, s.style))).collect();
    // Markdown emphasis cannot start or end with a space, and such styling is
    // invisible anyway, so drop it from the edges of each styled run.
    for attr in ATTRS {
        let mut i = 0;
        while i < chars.len() {
            let len = chars[i..].iter().take_while(|(_, s)| s.get(attr)).count();
            let run = &mut chars[i..i + len];
            for (_, s) in run.iter_mut().take_while(|(c, _)| c.is_whitespace()) {
                s.set(attr, false);
            }
            for (_, s) in run.iter_mut().rev().take_while(|(c, _)| c.is_whitespace()) {
                s.set(attr, false);
            }
            i += len + 1;
        }
    }
    let wanted = to_spans(&chars);
    // Use the plainest form that reads back as the same thing. HTML tags cover
    // the few overlaps that asterisks cannot express.
    for html in [false, true] {
        for escape in [Escape::None, Escape::OutsideCode, Escape::Everything] {
            let text = write_candidate(&chars, escape, html);
            if parse_inline(&text) == wanted {
                return text;
            }
        }
    }
    write_candidate(&chars, Escape::Everything, true)
}

fn write_candidate(chars: &[(char, Style)], escape: Escape, html: bool) -> String {
    let marker = |attr: Attr, opening: bool| match (attr, html) {
        (Attr::Bold, false) => "**",
        (Attr::Italic, false) => "*",
        _ => TAGS.iter().find(|(_, a, o)| *a == attr && *o == opening).unwrap().0,
    };
    let plain: Vec<char> = chars.iter().map(|(c, _)| *c).collect();
    let mut out = String::new();
    let mut open: Vec<Attr> = Vec::new();
    let mut code_until = 0;
    for (i, (c, style)) in chars.iter().enumerate() {
        while open.iter().any(|a| !style.get(*a)) {
            out.push_str(marker(open.pop().unwrap(), false));
        }
        let mut start: Vec<Attr> =
            ATTRS.into_iter().filter(|a| style.get(*a) && !open.contains(a)).collect();
        // The longest run goes outermost so that nesting stays valid.
        start.sort_by_key(|a| {
            std::cmp::Reverse(chars[i..].iter().take_while(|(_, s)| s.get(*a)).count())
        });
        for attr in start {
            out.push_str(marker(attr, true));
            open.push(attr);
        }
        if *c == '`' && i >= code_until && escape == Escape::OutsideCode {
            code_until = i + code_span(&plain[i..]).unwrap_or(0);
        }
        let special = matches!(c, '*' | '\\')
            || (*c == '`' && escape == Escape::Everything)
            || (*c == '<' && tag_at(&plain[i..]).is_some());
        if special && escape != Escape::None && i >= code_until {
            out.push('\\');
        }
        out.push(*c);
    }
    while let Some(attr) = open.pop() {
        out.push_str(marker(attr, false));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(text: &str, flags: &str) -> Span {
        let style = Style {
            bold: flags.contains('b'),
            italic: flags.contains('i'),
            underline: flags.contains('u'),
        };
        Span { text: text.into(), style }
    }

    #[test]
    fn untouched_files_are_preserved_byte_for_byte() {
        for source in [
            "# Title\n\ntext\n",
            "No heading\n* star\n+ plus\n- [X] done\n",
            "---\ntags: a\n---\n# Heading\n",
            "# T\n***\n* * *\n- - -\n`a*b` [x](http://a*b) \\[ \\_ 1\\. \n| a | b |\n",
            "# T\n```sh\n1. x\n1. y\n- *no*\n```\n  - nested\n007. bond\n",
            "# T\n**bold *both*** _under_ __strong__ a\\*b\n> quote  \n\n\n",
        ] {
            let (lines, sources) = parse(source);
            assert_eq!(serialize(&lines, &sources), source);
        }
    }

    #[test]
    fn headers_split_and_join() {
        for (source, title, body) in [
            ("# T\n\nx\n", Some("T"), "x\n"),
            ("# T\nx\n", Some("T"), "x\n"),
            ("# T\n\n\nx\n", Some("T"), "\nx\n"),
            ("# T\n", Some("T"), ""),
            ("# **a** \\*b\\* <u>c</u>\n\nx\n", Some("a *b* c"), "x\n"),
            ("x\n# y\n", None, "x\n# y\n"),
            ("## x\n", None, "## x\n"),
            ("# \nx\n", None, "# \nx\n"),
            ("---\na: b\n---\n# T\n", None, "---\na: b\n---\n# T\n"),
            ("", None, ""),
        ] {
            let (header, rest) = split_header(source);
            assert_eq!((header.as_ref().map(|h| h.title.as_str()), rest.as_str()), (title, body));
            assert_eq!(join_header(header.as_ref(), &rest), source);
        }
        // A blank first line of the text survives next to a tight heading.
        let (header, _) = split_header("# T\nx\n");
        let text = join_header(header.as_ref(), "\nx\n");
        assert_eq!(split_header(&text).1, "\nx\n");
    }

    #[test]
    fn new_titles_read_back() {
        let tight = split_header("# T\nx\n").0;
        for title in ["Trip <u>plan</u> & *more*", "a_b `c*` #1 \\", "- [ ] x", "# x", "é😀"] {
            for old in [None, tight.as_ref()] {
                let text = join_header(Some(&Header::new(title, old)), "x\n");
                let (header, body) = split_header(&text);
                assert_eq!((header.unwrap().title.as_str(), body.as_str()), (title, "x\n"));
                assert_eq!(text.contains("\n\n"), old.is_none());
            }
        }
    }

    #[test]
    fn parses_blocks() {
        let (lines, _) = parse("T\n- a\n- [ ] b\n- [x] c\n3. d\n## e\n");
        let kinds: Vec<Kind> = lines.iter().map(|l| l.kind).collect();
        use Kind::*;
        assert_eq!(kinds, [Plain, Bullet, Check(false), Check(true), Number(3), Plain]);
        assert_eq!(lines[5].text(), "## e");
    }

    #[test]
    fn nesting_follows_indentation() {
        for (source, levels) in [
            ("- a\n  - b\n    - c\n  - d\n- e\n", &[0, 1, 2, 1, 0][..]),
            ("- a\n    - b\n        - c\n", &[0, 1, 2]),
            ("- a\n\t- b\n\t\t- [x] c\n", &[0, 1, 2]),
            ("1. a\n   - b\n10. c\n    1. d\n", &[0, 1, 0, 1]),
            // Too little, a blank line, more text of the item, and other text.
            ("1. a\n  - b\n", &[0, 0]),
            ("- a\n\n  - b\n", &[0, 0, 1]),
            ("- a\n  text\n  - b\n", &[0, 0, 1]),
            ("- a\ntext\n  - b\n", &[0, 0, 0]),
        ] {
            let (lines, sources) = parse(source);
            assert_eq!(lines.iter().map(|l| l.level).collect::<Vec<_>>(), levels, "{source}");
            assert_eq!(serialize(&lines, &sources), source);
        }
        // Not lists.
        for source in ["    - code\n", "- a\n      - far\n", "  text\n"] {
            assert_eq!(parse(source).0.last().unwrap().kind, Kind::Plain, "{source}");
        }
        let deep: String = (0..12).map(|i| format!("{}- x\n", "  ".repeat(i))).collect();
        let (lines, sources) = parse(&deep);
        assert_eq!(lines.iter().map(|l| l.level).max(), Some(MAX_LEVEL));
        assert_eq!(serialize(&lines, &sources), deep);
    }

    #[test]
    fn moved_items_stay_nested() {
        // Indentation that was right below a bullet is not below a number.
        let (mut lines, sources) = parse("- a\n  - b\n    - c\n");
        lines[0].kind = Kind::Number(10);
        assert_eq!(serialize(&lines, &sources), "10. a\n    - b\n      - c\n");
        lines[1].level = 0;
        lines[2].level = 1;
        assert_eq!(serialize(&lines, &sources), "10. a\n- b\n  - c\n");
    }

    #[test]
    fn any_nesting_round_trips() {
        let mut seed = 7u32;
        let mut next = |n: u32| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 8) % n
        };
        for _ in 0..5_000 {
            let mut limit = 0;
            let mut lines = Vec::new();
            for i in 0..next(12) + 1 {
                let kind = match next(6) {
                    0 => Kind::Plain,
                    1 | 2 => Kind::Bullet,
                    3 => Kind::Check(next(2) == 0),
                    _ => Kind::Number([1, 9, 10, 123][next(4) as usize]),
                };
                let level = if kind == Kind::Plain { 0 } else { next(limit + 1) as u8 };
                limit = if kind == Kind::Plain { 0 } else { u32::from(MAX_LEVEL.min(level + 1)) };
                lines.push(Line { kind, level, spans: literal(&format!("x{i}")) });
            }
            let text = serialize(&lines, &Sources::new());
            let (read, sources) = parse(&text);
            assert_eq!(read, lines, "{text}");
            assert_eq!(serialize(&read, &sources), text);
        }
    }

    #[test]
    fn letters_count_up() {
        for (n, text) in [(0, "0"), (1, "a"), (26, "z"), (27, "aa"), (52, "az"), (703, "aaa")] {
            assert_eq!((letters(n), from_letters(text)), (text.into(), Some(n)));
        }
        assert!((1..2000).all(|n| from_letters(&letters(n)) == Some(n)));
        assert!(["", "A", "a1", "1", "aaaaaaaaaa"].iter().all(|t| from_letters(t).is_none()));
    }

    #[test]
    fn writes_expected_markdown() {
        let write = |s: &[Span]| write_inline(s);
        assert_eq!(write(&[span("a", "b"), span("b", "i"), span("c", "u")]), "**a***b*<u>c</u>");
        assert_eq!(write(&[span("bold ", "b"), span("x", "")]), "**bold** x");
        assert_eq!(write(&[span("all", "biu")]), "***<u>all</u>***");
        assert_eq!(write(&[span("5 * 3 snake_case", "")]), "5 * 3 snake_case");
        assert_eq!(write(&[span("*lit*", "")]), "\\*lit\\*");
        assert_eq!(write(&[span("`a*b*` *c*", "")]), "`a*b*` \\*c\\*");
        assert_eq!(write(&[span("<u>x</u>", "")]), "\\<u>x\\</u>");
    }

    #[test]
    fn emphasis_follows_commonmark() {
        assert_eq!(parse_inline("**a *b***"), [span("a ", "b"), span("b", "bi")]);
        assert_eq!(parse_inline("***x***"), [span("x", "bi")]);
        assert_eq!(parse_inline("a * b * c"), [span("a * b * c", "")]);
        assert_eq!(parse_inline("**open"), [span("**open", "")]);
        assert_eq!(parse_inline("<u>open"), [span("<u>open", "")]);
    }

    #[test]
    fn any_styled_text_round_trips() {
        // Small deterministic generator: every awkward character in every style.
        let alphabet: Vec<char> = "ab *\\`<u></u><b>é😀.\"_[".chars().collect();
        let mut seed = 42u32;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 8) as usize % n
        };
        for _ in 0..50_000 {
            let mut spans: Vec<Span> = Vec::new();
            for _ in 0..next(5) + 1 {
                let text: String =
                    (0..next(5) + 1).map(|_| alphabet[next(alphabet.len())]).collect();
                spans.push(span(&text, ["", "b", "i", "u", "bi", "bu", "iu", "biu"][next(8)]));
            }
            let text = write_inline(&spans);
            let read = parse_inline(&text);
            let plain = |s: &[Span]| s.iter().map(|s| s.text.as_str()).collect::<String>();
            assert_eq!(plain(&read), plain(&spans), "{text:?}");
            let visible = |s: &[Span]| -> Vec<(char, Style)> {
                let chars = s.iter().flat_map(|s| s.text.chars().map(|c| (c, s.style)));
                chars.filter(|(c, _)| !c.is_whitespace()).collect()
            };
            assert_eq!(visible(&read), visible(&spans), "{text:?}");
        }
    }

    #[test]
    fn blank_documents_are_empty() {
        let (lines, sources) = parse("");
        assert_eq!(serialize(&lines, &sources), "");
    }
}
