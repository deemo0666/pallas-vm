//! grep (GNU grep 3.11, C locale) over files in the workspace.
//!
//! Accepted: -r, -E/-G/-F, -e PATTERN, -i/-y, --no-ignore-case, -v, -w, -x, -n, -h/-H, -l, -L,
//! -c, -q, -s, -m NUM, -A/-B/-C NUM and -NUM, -a, --include/--exclude (one kind), --exclude-dir,
//! --color=never/auto, --line-buffered, and file or directory operands. Basic and extended
//! regular expressions are translated to the Rust regex engine byte for byte; what has no exact
//! translation (back-references, stray backslashes, collating elements, ...) is declined, and so
//! is every file with NUL bytes that could change the output (grep's binary-file handling).
use super::fnmatch::{check, fnmatch};
use super::hash::plain_name;
use super::{decline, guest_type, Answer, Cancel, Kind, Output, Request};
use regex::bytes::{Regex, RegexBuilder};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq)]
enum Syntax {
    Basic,
    Extended,
    Fixed,
}

#[derive(Clone, Copy, PartialEq)]
enum List {
    None,
    Matching,
    NonMatching,
}

struct Options {
    syntax: Syntax,
    patterns: Vec<String>,
    ignore_case: bool,
    invert: bool,
    word: bool,
    line: bool,
    numbers: bool,
    filename: Option<bool>,
    list: List,
    count: bool,
    quiet: bool,
    silent: bool,
    max_count: Option<u64>,
    after: usize,
    before: usize,
    text: bool,
    /// -I: files with NUL bytes count as not matching.
    without_match: bool,
    recursive: bool,
    include: Vec<Vec<u8>>,
    exclude: Vec<Vec<u8>>,
    exclude_dir: Vec<Vec<u8>>,
    operands: Vec<String>,
}

fn number(text: &str) -> Result<u64, Answer> {
    if !text.is_empty() && text.len() < 10 && text.bytes().all(|b| b.is_ascii_digit()) {
        Ok(text.parse().unwrap())
    } else {
        decline("unusual number")
    }
}

fn parse(argv: &[String]) -> Result<Options, Answer> {
    let mut o = Options {
        syntax: Syntax::Basic, patterns: Vec::new(), ignore_case: false, invert: false, word: false, line: false,
        numbers: false, filename: None, list: List::None, count: false, quiet: false, silent: false, max_count: None,
        after: 0, before: 0, text: false, without_match: false, recursive: false, include: Vec::new(), exclude: Vec::new(),
        exclude_dir: Vec::new(), operands: Vec::new(),
    };
    let mut explicit_patterns = false;
    let mut positional: Vec<String> = Vec::new();
    let mut context: Option<usize> = None;
    let (mut after, mut before): (Option<usize>, Option<usize>) = (None, None);
    let mut i = 0;
    // GNU getopt: options may follow operands until "--".
    while i < argv.len() {
        let arg = &argv[i];
        i += 1;
        if arg == "--" {
            positional.extend(argv[i..].iter().cloned());
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (long, None),
            };
            let mut take = || -> Result<String, Answer> {
                if let Some(v) = &value {
                    return Ok(v.clone());
                }
                let v = argv.get(i).cloned().ok_or(Answer::Declined("missing value".into()))?;
                i += 1;
                Ok(v)
            };
            match name {
                "recursive" => o.recursive = true,
                "extended-regexp" => o.syntax = Syntax::Extended,
                "basic-regexp" => o.syntax = Syntax::Basic,
                "fixed-strings" => o.syntax = Syntax::Fixed,
                "regexp" => {
                    o.patterns.push(take()?);
                    explicit_patterns = true;
                }
                "ignore-case" => o.ignore_case = true,
                "no-ignore-case" => o.ignore_case = false,
                "invert-match" => o.invert = true,
                "word-regexp" => o.word = true,
                "line-regexp" => o.line = true,
                "line-number" => o.numbers = true,
                "with-filename" => o.filename = Some(true),
                "no-filename" => o.filename = Some(false),
                "files-with-matches" => o.list = List::Matching,
                "files-without-match" => o.list = List::NonMatching,
                "count" => o.count = true,
                "quiet" | "silent" => o.quiet = true,
                "no-messages" => o.silent = true,
                "max-count" => o.max_count = Some(number(&take()?)?),
                "after-context" => after = Some(number(&take()?)? as usize),
                "before-context" => before = Some(number(&take()?)? as usize),
                "context" => context = Some(number(&take()?)? as usize),
                "text" => o.text = true,
                "binary-files" => match take()?.as_str() {
                    "binary" => { o.text = false; o.without_match = false; }
                    "text" => o.text = true,
                    "without-match" => { o.text = false; o.without_match = true; }
                    _ => return decline("binary-files type"),
                },
                "include" => o.include.push(take()?.into_bytes()),
                "exclude" => o.exclude.push(take()?.into_bytes()),
                "exclude-dir" => o.exclude_dir.push(take()?.into_bytes()),
                "color" | "colour" => match value.as_deref() {
                    None | Some("never") | Some("auto") | Some("tty") | Some("if-tty") | Some("none") | Some("no") => {}
                    _ => return decline("colour"),
                },
                "line-buffered" => {}
                other => return decline(format!("option --{other}")),
            }
            continue;
        }
        if arg.len() > 1 && arg.starts_with('-') {
            let flags = arg[1..].as_bytes();
            let mut k = 0;
            // -NUM is context.
            if flags[0].is_ascii_digit() {
                let digits: String = flags.iter().take_while(|b| b.is_ascii_digit()).map(|&b| b as char).collect();
                if digits.len() != flags.len() {
                    return decline("digits mixed with flags");
                }
                context = Some(number(&digits)? as usize);
                continue;
            }
            while k < flags.len() {
                let flag = flags[k];
                k += 1;
                let mut value = || -> Result<String, Answer> {
                    if k < flags.len() {
                        let v = String::from_utf8(flags[k..].to_vec()).unwrap();
                        k = flags.len();
                        return Ok(v);
                    }
                    let v = argv.get(i).cloned().ok_or(Answer::Declined("missing value".into()))?;
                    i += 1;
                    Ok(v)
                };
                match flag {
                    b'r' => o.recursive = true,
                    b'E' => o.syntax = Syntax::Extended,
                    b'G' => o.syntax = Syntax::Basic,
                    b'F' => o.syntax = Syntax::Fixed,
                    b'e' => {
                        o.patterns.push(value()?);
                        explicit_patterns = true;
                    }
                    b'i' | b'y' => o.ignore_case = true,
                    b'v' => o.invert = true,
                    b'w' => o.word = true,
                    b'x' => o.line = true,
                    b'n' => o.numbers = true,
                    b'H' => o.filename = Some(true),
                    b'h' => o.filename = Some(false),
                    b'l' => o.list = List::Matching,
                    b'L' => o.list = List::NonMatching,
                    b'c' => o.count = true,
                    b'q' => o.quiet = true,
                    b's' => o.silent = true,
                    b'm' => o.max_count = Some(number(&value()?)?),
                    b'A' => after = Some(number(&value()?)? as usize),
                    b'B' => before = Some(number(&value()?)? as usize),
                    b'C' => context = Some(number(&value()?)? as usize),
                    b'a' => o.text = true,
                    b'I' => { o.text = false; o.without_match = true; }
                    _ => return decline(format!("option -{}", flag as char)),
                }
            }
            continue;
        }
        positional.push(arg.clone());
    }
    if !explicit_patterns {
        if positional.is_empty() {
            return decline("no pattern");
        }
        o.patterns.push(positional.remove(0));
    }
    // A pattern with newlines is several patterns.
    o.patterns = o.patterns.iter().flat_map(|p| p.split('\n').map(str::to_string).collect::<Vec<_>>()).collect();
    o.operands = positional;
    o.after = after.or(context).unwrap_or(0);
    o.before = before.or(context).unwrap_or(0);
    Ok(o)
}

fn byte(out: &mut String, b: u8) {
    out.push_str(&format!("\\x{b:02X}"));
}

/// A POSIX bracket expression at pattern[start] == '[' as a Rust class; returns it and the index after.
fn bracket(p: &[u8], start: usize) -> Result<(String, usize), Answer> {
    let mut i = start + 1;
    let mut out = String::from("[");
    if p.get(i) == Some(&b'^') {
        out.push('^');
        i += 1;
    }
    let mut first = true;
    loop {
        let Some(&c) = p.get(i) else { return decline("unmatched [") };
        if c == b']' && !first {
            out.push(']');
            return Ok((out, i + 1));
        }
        first = false;
        if c == b'[' {
            match p.get(i + 1) {
                Some(b':') => {
                    let Some(end) = p[i + 2..].windows(2).position(|w| w == b":]") else { return decline("class") };
                    let name = std::str::from_utf8(&p[i + 2..i + 2 + end]).unwrap_or("");
                    if !["alpha", "digit", "alnum", "upper", "lower", "space", "blank", "punct", "print", "graph", "cntrl", "xdigit"].contains(&name) {
                        return decline("class name");
                    }
                    out.push_str(&format!("[:{name}:]"));
                    i += end + 4;
                    continue;
                }
                Some(b'.') | Some(b'=') => return decline("collating element"),
                _ => {}
            }
        }
        // Backslash is an ordinary character inside brackets.
        if p.get(i + 1) == Some(&b'-') && p.get(i + 2).is_some_and(|&n| n != b']') {
            let hi = p[i + 2];
            if hi == b'[' || hi < c {
                return decline("range");
            }
            byte(&mut out, c);
            out.push('-');
            byte(&mut out, hi);
            i += 3;
        } else {
            byte(&mut out, c);
            i += 1;
        }
    }
}

const WORD: &str = "[0-9A-Za-z_]";
const NOT_WORD: &str = "[^0-9A-Za-z_]";

/// A GNU basic or extended regular expression as a Rust regex over bytes.
fn translate(pattern: &str, syntax: Syntax) -> Result<String, Answer> {
    let p = pattern.as_bytes();
    let mut out = String::new();
    if syntax == Syntax::Fixed {
        for &b in p {
            byte(&mut out, b);
        }
        return Ok(out);
    }
    let ere = syntax == Syntax::Extended;
    let mut i = 0;
    // Where '*' is a literal and '^' an anchor (basic), or a repetition is invalid (extended).
    let mut at_start = true;
    // A repetition may not follow another (Rust reads "*?" as lazy, and rejects "**").
    let mut repeatable = false;
    let mut depth = 0i32;
    while i < p.len() {
        let c = p[i];
        let mut next_start = false;
        let mut next_repeatable = true;
        if c == b'\\' {
            let Some(&n) = p.get(i + 1) else { return decline("trailing backslash") };
            i += 2;
            match n {
                b'(' if !ere => {
                    out.push('(');
                    depth += 1;
                    next_start = true;
                    next_repeatable = false;
                }
                b')' if !ere => {
                    if depth == 0 {
                        return decline("unbalanced");
                    }
                    depth -= 1;
                    out.push(')');
                }
                b'|' if !ere => {
                    out.push('|');
                    next_start = true;
                    next_repeatable = false;
                }
                b'{' if !ere => {
                    if !repeatable || at_start {
                        return decline("interval position");
                    }
                    let end = p[i..].windows(2).position(|w| w == b"\\}").ok_or(Answer::Declined("interval".into()))?;
                    let body = std::str::from_utf8(&p[i..i + end]).unwrap_or("");
                    interval(&mut out, body)?;
                    i += end + 2;
                    next_repeatable = false;
                }
                b'+' | b'?' if !ere => {
                    if !repeatable || at_start {
                        return decline("repetition position");
                    }
                    out.push(n as char);
                    next_repeatable = false;
                }
                b'<' => { out.push_str("\\b{start}"); next_repeatable = false; }
                b'>' => { out.push_str("\\b{end}"); next_repeatable = false; }
                b'b' => { out.push_str("\\b"); next_repeatable = false; }
                b'B' => { out.push_str("\\B"); next_repeatable = false; }
                b'`' => { out.push_str("\\A"); next_repeatable = false; }
                b'\'' => { out.push_str("\\z"); next_repeatable = false; }
                b'w' => out.push_str(WORD),
                b'W' => out.push_str(NOT_WORD),
                b's' => out.push_str("[[:space:]]"),
                b'S' => out.push_str("[^[:space:]]"),
                b'.' | b'*' | b'[' | b']' | b'^' | b'$' | b'\\' => byte(&mut out, n),
                b'(' | b')' | b'|' | b'{' | b'}' | b'+' | b'?' if ere => byte(&mut out, n),
                _ => return decline("escape"),
            }
        } else {
            i += 1;
            match c {
                b'[' => {
                    let (class, next) = bracket(p, i - 1)?;
                    out.push_str(&class);
                    i = next;
                }
                b'.' => out.push('.'),
                b'*' if !ere && at_start => byte(&mut out, c),
                b'*' | b'+' | b'?' if ere || c == b'*' => {
                    if !repeatable || at_start {
                        return decline("repetition position");
                    }
                    out.push(c as char);
                    next_repeatable = false;
                }
                b'{' if ere => {
                    if !repeatable || at_start {
                        return decline("interval position");
                    }
                    let end = p[i..].iter().position(|&b| b == b'}').ok_or(Answer::Declined("interval".into()))?;
                    let body = std::str::from_utf8(&p[i..i + end]).unwrap_or("");
                    interval(&mut out, body)?;
                    i += end + 1;
                    next_repeatable = false;
                }
                b'(' if ere => {
                    out.push('(');
                    depth += 1;
                    next_start = true;
                    next_repeatable = false;
                }
                b')' if ere => {
                    if depth == 0 {
                        return decline("unbalanced");
                    }
                    depth -= 1;
                    out.push(')');
                }
                b'|' if ere => {
                    out.push('|');
                    next_start = true;
                    next_repeatable = false;
                }
                b'^' if ere || at_start => {
                    out.push('^');
                    // "^*" in a basic expression: the star is literal.
                    next_start = !ere;
                    next_repeatable = false;
                }
                b'$' => {
                    let anchor = ere || i == p.len() || p[i..].starts_with(b"\\)") || p[i..].starts_with(b"\\|");
                    if anchor {
                        out.push('$');
                        next_repeatable = false;
                    } else {
                        byte(&mut out, c);
                    }
                }
                _ => byte(&mut out, c),
            }
        }
        at_start = next_start;
        repeatable = next_repeatable;
    }
    if depth != 0 {
        return decline("unbalanced");
    }
    Ok(out)
}

fn interval(out: &mut String, body: &str) -> Result<(), Answer> {
    let valid = |s: &str| !s.is_empty() && s.len() < 4 && s.bytes().all(|b| b.is_ascii_digit());
    let ok = match body.split_once(',') {
        None => valid(body),
        Some((a, b)) => (a.is_empty() || valid(a)) && (b.is_empty() || valid(b)) && !(a.is_empty() && b.is_empty())
            && (a.is_empty() || b.is_empty() || a.parse::<u32>().unwrap() <= b.parse::<u32>().unwrap()),
    };
    if !ok {
        return decline("interval");
    }
    let body = if body.starts_with(',') { format!("0{body}") } else { body.to_string() };
    out.push_str(&format!("{{{body}}}"));
    Ok(())
}

fn build(o: &Options) -> Result<Regex, Answer> {
    if o.word && o.line {
        return decline("-w with -x");
    }
    let mut parts = Vec::new();
    for pattern in &o.patterns {
        if o.word && pattern.is_empty() {
            return decline("empty word pattern");
        }
        parts.push(format!("(?:{})", translate(pattern, o.syntax)?));
    }
    let body = parts.join("|");
    let full = if o.line {
        format!("^(?:{body})$")
    } else if o.word {
        format!("(?:^|{NOT_WORD})(?:{body})(?:{NOT_WORD}|$)")
    } else {
        body
    };
    RegexBuilder::new(&full)
        .unicode(false)
        .case_insensitive(o.ignore_case)
        .dot_matches_new_line(true)
        .size_limit(64 << 20)
        .build()
        .map_err(|_| Answer::Declined("regex".into()))
}

struct Run<'a> {
    o: Options,
    regex: Regex,
    out: Output,
    out_file: bool,
    /// The last line printed (file serial, line index), for context separators.
    printed_any: bool,
    selected_any: bool,
    errors: bool,
    stop: bool,
    cancel: Cancel<'a>,
    stdout_file: Option<PathBuf>,
    /// Standard output is /dev/null: grep then prints nothing, binary-file notes included.
    quiet_output: bool,
    entries: usize,
}

impl<'a> Run<'a> {
    fn message(&mut self, shown: &[u8], what: &str) -> Result<(), Answer> {
        self.errors = true;
        if !self.o.silent {
            let name = std::str::from_utf8(shown).map_err(|_| Answer::Declined("name".into()))?;
            if !plain_name(name) {
                return decline("name would be quoted");
            }
            self.out.err(&format!("grep: {name}: {what}\n"));
        }
        Ok(())
    }

    fn file(&mut self, shown: &[u8], phone: &Path) -> Result<(), Answer> {
        if (self.cancel)() {
            return decline("cancelled");
        }
        if self.stdout_file.as_deref() == Some(phone) {
            let listing = self.o.list != List::None || self.o.quiet || self.o.count;
            if !listing && self.o.max_count.is_none_or(|m| m > 1) {
                return self.message(shown, "input file is also the output");
            }
        }
        // Cap single-file memory usage in-process; larger files fall back to guest grep.
        const MAX_FILE_BYTES: u64 = 32 << 20;
        if let Ok(meta) = std::fs::metadata(phone) {
            if meta.len() > MAX_FILE_BYTES {
                return decline("file too large");
            }
        }
        let data = match std::fs::read(phone) {
            Ok(data) => data,
            Err(_) => return decline("unreadable file"),
        };
        // grep's binary files: NUL in its first read (at least 92 KiB) makes the whole file binary.
        // NUL bytes then end lines too, no line is printed, and a match is reported on stderr.
        let first_nul = if self.o.text { None } else { data.iter().position(|&b| b == 0) };
        if first_nul.is_some_and(|at| at >= 92 * 1024) {
            return decline("NUL past grep's first read");
        }
        let binary = first_nul.is_some();
        let mut lines: Vec<&[u8]> = if binary {
            data.split(|&b| b == b'\n' || b == 0).collect()
        } else {
            data.split(|&b| b == b'\n').collect()
        };
        if data.ends_with(b"\n") || data.ends_with(b"\0") && binary || data.is_empty() {
            lines.pop();
        }
        let selected: Vec<bool> = if binary && self.o.without_match {
            vec![false; lines.len()]
        } else {
            lines.iter().map(|l| self.regex.is_match(l) != self.o.invert).collect()
        };
        let count_all = selected.iter().filter(|&&s| s).count() as u64;
        let limit = self.o.max_count.unwrap_or(u64::MAX);
        let count = count_all.min(limit);
        if count > 0 {
            self.selected_any = true;
        }
        if self.o.quiet {
            if count > 0 {
                self.stop = true;
            }
            return Ok(());
        }
        if binary && self.o.list == List::None && !self.o.count {
            if count > 0 && !self.quiet_output {
                let mut message = b"grep: ".to_vec();
                message.extend_from_slice(shown);
                message.extend_from_slice(b": binary file matches\n");
                self.out.stderr.extend_from_slice(&message);
            }
            return Ok(());
        }
        match self.o.list {
            List::Matching => {
                if count > 0 {
                    self.out.out(shown)?;
                    self.out.out(b"\n")?;
                }
                return Ok(());
            }
            List::NonMatching => {
                if count == 0 {
                    self.out.out(shown)?;
                    self.out.out(b"\n")?;
                }
                return Ok(());
            }
            List::None => {}
        }
        if self.o.count {
            if self.out_file {
                self.out.out(shown)?;
                self.out.out(b":")?;
            }
            self.out.out(format!("{count}\n").as_bytes())?;
            return Ok(());
        }
        // Lines with context, as grep prints them.
        let context = self.o.after > 0 || self.o.before > 0;
        let mut last_printed: Option<usize> = None;
        let mut taken = 0u64;
        let mut after_left = 0usize;
        let mut index = 0;
        while index < lines.len() {
            let is_selected = selected[index] && taken < limit;
            if is_selected {
                let from = index.saturating_sub(self.o.before);
                let from = match last_printed {
                    Some(last) => from.max(last + 1),
                    None => from,
                };
                if context && self.printed_any && last_printed.is_none_or(|last| from > last + 1) {
                    self.out.out(b"--\n")?;
                }
                for j in from..index {
                    self.line(shown, j, lines[j], b'-')?;
                }
                self.line(shown, index, lines[index], b':')?;
                last_printed = Some(index);
                taken += 1;
                after_left = self.o.after;
            } else if after_left > 0 {
                // Trailing context; once the limit is reached matching lines are context too.
                self.line(shown, index, lines[index], b'-')?;
                last_printed = Some(index);
                after_left -= 1;
            } else if taken >= limit {
                break;
            }
            index += 1;
        }
        Ok(())
    }

    fn line(&mut self, shown: &[u8], index: usize, text: &[u8], sep: u8) -> Result<(), Answer> {
        self.printed_any = true;
        if self.out_file {
            self.out.out(shown)?;
            self.out.out(&[sep])?;
        }
        if self.o.numbers {
            self.out.out(format!("{}", index + 1).as_bytes())?;
            self.out.out(&[sep])?;
        }
        self.out.out(text)?;
        self.out.out(b"\n")
    }

    fn excluded_file(&self, name: &[u8]) -> bool {
        if !self.o.include.is_empty() {
            return !self.o.include.iter().any(|p| fnmatch(p, name, false));
        }
        self.o.exclude.iter().any(|p| fnmatch(p, name, false))
    }

    fn dir(&mut self, shown: &[u8], phone: &Path) -> Result<(), Answer> {
        let reader = std::fs::read_dir(phone).map_err(|_| Answer::Declined("unreadable directory".into()))?;
        let mut items = Vec::new();
        for item in reader {
            items.push(item.map_err(|_| Answer::Declined("directory read failed".into()))?);
        }
        // Past this many entries gnulib's fts sorts them by inode number.
        if items.len() > 10_000 {
            return decline("very large directory");
        }
        for item in items {
            if self.stop {
                return Ok(());
            }
            self.entries += 1;
            if self.entries > 200_000 {
                return decline("too many entries");
            }
            let name = item.file_name();
            let name = name.as_encoded_bytes();
            let child = item.path();
            let file_type = item.file_type().map_err(|_| Answer::Declined("entry type".into()))?;
            let kind = if file_type.is_dir() {
                Kind::Dir
            } else if file_type.is_symlink() {
                Kind::Link
            } else {
                guest_type(&child).unwrap_or(Kind::Other)
            };
            let mut child_shown = shown.to_vec();
            if !child_shown.is_empty() && !child_shown.ends_with(b"/") {
                child_shown.push(b'/');
            }
            child_shown.extend_from_slice(name);
            match kind {
                Kind::Dir => {
                    if self.o.exclude_dir.iter().any(|p| fnmatch(p, name, false)) {
                        continue;
                    }
                    self.dir(&child_shown, &child)?;
                }
                Kind::File => {
                    if self.excluded_file(name) {
                        continue;
                    }
                    self.file(&child_shown, &child)?;
                }
                // Links are not followed and nodes not read when recursing.
                Kind::Link | Kind::Other => {}
            }
        }
        Ok(())
    }
}

pub fn run(request: &Request, cancel: Cancel) -> Result<Answer, Answer> {
    if !request.c_locale() || request.env("POSIXLY_CORRECT").is_some() || request.env("GREP_OPTIONS").is_some() {
        return decline("locale or environment");
    }
    let o = parse(&request.argv)?;
    if o.max_count == Some(0) {
        return decline("-m 0");
    }
    if !o.include.is_empty() && !o.exclude.is_empty() {
        return decline("--include with --exclude");
    }
    for p in o.include.iter().chain(&o.exclude).chain(&o.exclude_dir) {
        if check(p).is_err() {
            return decline("glob");
        }
    }
    let regex = build(&o)?;
    let implicit = o.operands.is_empty();
    if implicit && !o.recursive {
        return decline("reads standard input");
    }
    if o.operands.iter().any(|a| a == "-") {
        return decline("reads standard input");
    }
    let operands: Vec<String> = if implicit { vec![".".into()] } else { o.operands.clone() };
    let out_file_initial: i32 = match o.filename {
        None if operands.len() <= 1 => if o.recursive { -1 } else { 0 },
        None => 1,
        Some(true) => 1,
        Some(false) => 0,
    };
    let stdout_file = match request.stdout_file() {
        Some(guest) => Some(request.resolve(guest, true)?.0),
        None => None,
    };
    let mut run = Run {
        o, regex, out: Output::new(request.limit), out_file: out_file_initial == 1, printed_any: false,
        selected_any: false, errors: false, stop: false, cancel, stdout_file, quiet_output: request.stdout == "null", entries: 0,
    };
    let mut resolved = out_file_initial >= 0;
    for operand in &operands {
        if run.stop {
            break;
        }
        let (phone, kind) = request.resolve(operand, true)?;
        // Exclusions apply to operands too (files by --include/--exclude, directories by
        // --exclude-dir), matched by name suffix: not reproduced, so such a command is declined.
        if !implicit {
            let file_rules = !(run.o.include.is_empty() && run.o.exclude.is_empty());
            match kind {
                Some(Kind::Dir) if !run.o.exclude_dir.is_empty() => return decline("--exclude-dir with a directory operand"),
                Some(Kind::Dir) => {}
                _ if file_rules => return decline("--include/--exclude with a file operand"),
                _ => {}
            }
        }
        if !resolved {
            run.out_file = kind == Some(Kind::Dir);
            resolved = true;
        }
        let shown: &[u8] = if implicit { b"" } else { operand.as_bytes() };
        match kind {
            None => run.message(operand.as_bytes(), "No such file or directory")?,
            Some(Kind::Dir) if run.o.recursive => run.dir(shown, &phone)?,
            Some(Kind::Dir) => run.message(operand.as_bytes(), "Is a directory")?,
            Some(Kind::File) => run.file(operand.as_bytes(), &phone)?,
            Some(_) => return decline("operand is a link or node"),
        }
    }
    let code = if run.o.quiet && run.selected_any {
        0
    } else if run.errors {
        2
    } else if run.selected_any {
        0
    } else {
        1
    };
    run.out.done(code)
}
