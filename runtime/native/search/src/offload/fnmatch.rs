//! fnmatch(3) as glibc does it in the C locale with no flags or FNM_CASEFOLD: what find's
//! -name/-path and grep's --include/--exclude use. `*` and `?` match any byte, '/' and a leading
//! '.' included. Patterns with what this does not do (collating symbols, equivalence classes, a
//! lone trailing backslash) are reported as unsupported.

#[derive(Debug)]
pub struct Unsupported;

pub fn check(pattern: &[u8]) -> Result<(), Unsupported> {
    if pattern.windows(2).any(|w| w == b"[=" || w == b"[.") {
        return Err(Unsupported);
    }
    let mut i = 0;
    while i < pattern.len() {
        if pattern[i] == b'\\' {
            if i + 1 >= pattern.len() {
                return Err(Unsupported);
            }
            i += 1;
        }
        i += 1;
    }
    Ok(())
}

fn fold(b: u8, casefold: bool) -> u8 {
    if casefold { b.to_ascii_lowercase() } else { b }
}

fn class(name: &[u8], b: u8) -> Option<bool> {
    Some(match name {
        b"alpha" => b.is_ascii_alphabetic(),
        b"digit" => b.is_ascii_digit(),
        b"alnum" => b.is_ascii_alphanumeric(),
        b"upper" => b.is_ascii_uppercase(),
        b"lower" => b.is_ascii_lowercase(),
        b"space" => matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c),
        b"blank" => matches!(b, b' ' | b'\t'),
        b"punct" => b.is_ascii_punctuation(),
        b"print" => (0x20..0x7f).contains(&b),
        b"graph" => (0x21..0x7f).contains(&b),
        b"cntrl" => b < 0x20 || b == 0x7f,
        b"xdigit" => b.is_ascii_hexdigit(),
        _ => return None,
    })
}

/// Matches a bracket expression starting at pattern[start] == '['. Returns the index after it
/// and whether `c` matched, or None when it is not a complete bracket (then '[' is literal).
fn bracket(pattern: &[u8], start: usize, c: u8, casefold: bool) -> Option<(usize, bool)> {
    let mut i = start + 1;
    let negate = i < pattern.len() && (pattern[i] == b'!' || pattern[i] == b'^');
    if negate {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    loop {
        if i >= pattern.len() {
            return None;
        }
        let mut lo = pattern[i];
        if lo == b']' && !first {
            i += 1;
            break;
        }
        first = false;
        if lo == b'[' && i + 1 < pattern.len() && pattern[i + 1] == b':' {
            let end = pattern[i + 2..].windows(2).position(|w| w == b":]")? + i + 2;
            let name = &pattern[i + 2..end];
            let hit = class(name, c)
                .or_else(|| None)?;
            // [:upper:]/[:lower:] under case folding match either case.
            let hit = hit || (casefold && (name == b"upper" || name == b"lower") && c.is_ascii_alphabetic());
            matched |= hit;
            i = end + 2;
            continue;
        }
        if lo == b'\\' && i + 1 < pattern.len() {
            i += 1;
            lo = pattern[i];
        }
        i += 1;
        let mut hi = lo;
        if i + 1 < pattern.len() && pattern[i] == b'-' && pattern[i + 1] != b']' {
            hi = pattern[i + 1];
            i += 2;
            if hi == b'\\' && i < pattern.len() {
                hi = pattern[i];
                i += 1;
            }
        }
        if casefold {
            let l = c.to_ascii_lowercase();
            let u = c.to_ascii_uppercase();
            matched |= (lo <= l && l <= hi) || (lo <= u && u <= hi);
        } else {
            matched |= lo <= c && c <= hi;
        }
    }
    Some((i, matched != negate))
}

pub fn fnmatch(pattern: &[u8], text: &[u8], casefold: bool) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    loop {
        if p < pattern.len() {
            let step = match pattern[p] {
                b'*' => {
                    while p < pattern.len() && pattern[p] == b'*' {
                        p += 1;
                    }
                    star = Some((p, t));
                    continue;
                }
                b'?' if t < text.len() => Some(p + 1),
                b'[' if t < text.len() => match bracket(pattern, p, text[t], casefold) {
                    Some((next, true)) => Some(next),
                    Some((_, false)) => None,
                    None => (fold(text[t], casefold) == b'[').then_some(p + 1),
                },
                b'\\' if t < text.len() && p + 1 < pattern.len() => {
                    (fold(pattern[p + 1], casefold) == fold(text[t], casefold)).then_some(p + 2)
                }
                b if t < text.len() => (fold(b, casefold) == fold(text[t], casefold)).then_some(p + 1),
                _ => None,
            };
            if let Some(next) = step {
                p = next;
                t += 1;
                continue;
            }
        } else if t == text.len() {
            return true;
        }
        match star {
            Some((sp, st)) if st < text.len() => {
                star = Some((sp, st + 1));
                p = sp;
                t = st + 1;
            }
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fnmatch;
    #[test]
    fn basics() {
        assert!(fnmatch(b"*.rs", b"a.rs", false));
        assert!(fnmatch(b"*.rs", b".rs", false));
        assert!(fnmatch(b"*", b"a/b", false));
        assert!(!fnmatch(b"*.rs", b"a.rsx", false));
        assert!(fnmatch(b"a?c", b"abc", false));
        assert!(fnmatch(b"[a-c]x", b"bx", false));
        assert!(!fnmatch(b"[!a-c]x", b"bx", false));
        assert!(fnmatch(b"[]]", b"]", false));
        assert!(fnmatch(b"[[:digit:]]*", b"9z", false));
        assert!(fnmatch(b"\\*", b"*", false));
        assert!(fnmatch(b"[", b"[", false));
        assert!(fnmatch(b"*.SWIFT", b"x.swift", true));
        assert!(fnmatch(b"*/node_modules/*", b"./a/node_modules/b", false));
    }
}
