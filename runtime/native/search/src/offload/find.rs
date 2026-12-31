//! find (GNU findutils 4.9) over the workspace: in the guest every directory read and stat is a
//! round trip through 9p.
//!
//! Accepted: starting points, -P, global options -maxdepth/-mindepth/-depth/-noleaf before any
//! test, tests -name -iname -path -wholename -ipath -iwholename -type (f, d, l) -empty -true
//! -false, actions -print -print0 -prune -quit, operators ( ) ! -not -a -and -o -or. Anything else
//! is declined. Entries come in directory order, the order the guest's 9p mount lists them in.
use super::fnmatch::{check, fnmatch};
use super::hash::plain_name;
use super::{decline, guest_type, Answer, Cancel, Kind, Output, Request};
use std::path::Path;

enum Expr {
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Name { pattern: Vec<u8>, casefold: bool, whole: bool },
    Type(Vec<Kind>),
    Empty,
    Const(bool),
    Print(u8),
    Prune,
    Quit,
}

struct Parser<'a> {
    args: &'a [String],
    pos: usize,
    tests_seen: bool,
    actions: bool,
    maxdepth: Option<usize>,
    mindepth: usize,
    depth_first: bool,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a str> {
        self.args.get(self.pos).map(String::as_str)
    }

    fn value(&mut self) -> Result<&'a str, Answer> {
        self.pos += 1;
        match self.args.get(self.pos) {
            Some(v) => {
                self.pos += 1;
                Ok(v)
            }
            None => decline("missing argument"),
        }
    }

    fn or(&mut self) -> Result<Expr, Answer> {
        let mut left = self.and()?;
        while matches!(self.peek(), Some("-o") | Some("-or")) {
            self.pos += 1;
            let right = self.and()?;
            left = Expr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Expr, Answer> {
        let mut left = self.unary()?;
        loop {
            match self.peek() {
                None | Some("-o") | Some("-or") | Some(")") => return Ok(left),
                Some("-a") | Some("-and") => self.pos += 1,
                Some(",") => return decline("comma operator"),
                _ => {}
            }
            let right = self.unary()?;
            left = Expr::And(Box::new(left), Box::new(right));
        }
    }

    fn unary(&mut self) -> Result<Expr, Answer> {
        match self.peek() {
            Some("!") | Some("-not") => {
                self.pos += 1;
                Ok(Expr::Not(Box::new(self.unary()?)))
            }
            Some("(") => {
                self.pos += 1;
                let inner = self.or()?;
                if self.peek() != Some(")") {
                    return decline("unbalanced parentheses");
                }
                self.pos += 1;
                Ok(inner)
            }
            Some(_) => self.primary(),
            None => decline("expression ends early"),
        }
    }

    fn global(&mut self) -> Result<(), Answer> {
        // GNU find warns when a global option follows a test; that warning is not reproduced.
        if self.tests_seen {
            return decline("global option after a test");
        }
        Ok(())
    }

    fn primary(&mut self) -> Result<Expr, Answer> {
        let token = self.peek().unwrap_or_default();
        let number = |text: &str| -> Result<usize, Answer> {
            if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) && text.len() < 9 {
                Ok(text.parse().unwrap())
            } else {
                decline("unusual number")
            }
        };
        let expr = match token {
            "-maxdepth" => {
                self.global()?;
                self.maxdepth = Some(number(self.value()?)?);
                return Ok(Expr::Const(true));
            }
            "-mindepth" => {
                self.global()?;
                self.mindepth = number(self.value()?)?;
                return Ok(Expr::Const(true));
            }
            "-depth" | "-d" => {
                self.global()?;
                self.pos += 1;
                self.depth_first = true;
                return Ok(Expr::Const(true));
            }
            "-noleaf" => {
                self.global()?;
                self.pos += 1;
                return Ok(Expr::Const(true));
            }
            "-name" | "-iname" | "-path" | "-wholename" | "-ipath" | "-iwholename" => {
                let pattern = self.value()?.as_bytes().to_vec();
                if check(&pattern).is_err() {
                    return decline("pattern");
                }
                // GNU find warns about a '/' in -name patterns.
                let whole = token.ends_with("path") || token.ends_with("wholename");
                if !whole && pattern.contains(&b'/') {
                    return decline("slash in -name");
                }
                Expr::Name { pattern, casefold: token.starts_with("-i"), whole }
            }
            "-type" => {
                let mut kinds = Vec::new();
                for letter in self.value()?.split(',') {
                    kinds.push(match letter {
                        "f" => Kind::File,
                        "d" => Kind::Dir,
                        "l" => Kind::Link,
                        _ => return decline("file type"),
                    });
                }
                Expr::Type(kinds)
            }
            "-empty" => {
                self.pos += 1;
                Expr::Empty
            }
            "-true" | "-false" => {
                self.pos += 1;
                Expr::Const(token == "-true")
            }
            "-print" | "-print0" => {
                self.pos += 1;
                self.actions = true;
                Expr::Print(if token == "-print" { b'\n' } else { 0 })
            }
            "-prune" => {
                self.pos += 1;
                Expr::Prune
            }
            "-quit" => {
                self.pos += 1;
                self.actions = true;
                Expr::Quit
            }
            other => return decline(format!("find {other}")),
        };
        self.tests_seen = true;
        Ok(expr)
    }
}

struct Walk<'a> {
    expr: Expr,
    maxdepth: Option<usize>,
    mindepth: usize,
    depth_first: bool,
    out: Output,
    quit: bool,
    failed: bool,
    cancel: Cancel<'a>,
    entries: usize,
}

/// What evaluating the expression on one entry did besides its value.
#[derive(Default)]
struct Effects {
    prune: bool,
}

struct Entry<'p> {
    shown: &'p [u8],
    name: &'p [u8],
    phone: &'p Path,
    kind: Kind,
}

impl<'a> Walk<'a> {
    fn eval(&mut self, expr: *const Expr, entry: &Entry, effects: &mut Effects) -> Result<bool, Answer> {
        // A raw pointer: the expression is not changed while it is evaluated, only `out` and flags.
        let expr = unsafe { &*expr };
        Ok(match expr {
            Expr::And(a, b) => self.eval(&**a, entry, effects)? && self.eval(&**b, entry, effects)?,
            Expr::Or(a, b) => self.eval(&**a, entry, effects)? || self.eval(&**b, entry, effects)?,
            Expr::Not(a) => !self.eval(&**a, entry, effects)?,
            Expr::Name { pattern, casefold, whole } => {
                fnmatch(pattern, if *whole { entry.shown } else { entry.name }, *casefold)
            }
            Expr::Type(kinds) => kinds.contains(&entry.kind),
            Expr::Empty => match entry.kind {
                Kind::File => entry.phone.metadata().map(|m| m.len() == 0).unwrap_or(false),
                Kind::Dir => std::fs::read_dir(entry.phone).map(|mut d| d.next().is_none()).unwrap_or(false),
                _ => false,
            },
            Expr::Const(value) => *value,
            Expr::Print(end) => {
                self.out.out(entry.shown)?;
                self.out.out(&[*end])?;
                true
            }
            Expr::Prune => {
                effects.prune = true;
                true
            }
            Expr::Quit => {
                self.quit = true;
                true
            }
        })
    }

    fn visit(&mut self, shown: &[u8], name: &[u8], phone: &Path, kind: Kind, depth: usize) -> Result<(), Answer> {
        if (self.cancel)() {
            return decline("cancelled");
        }
        self.entries += 1;
        if self.entries > 200_000 {
            return decline("too many entries");
        }
        let entry = Entry { shown, name, phone, kind };
        let mut effects = Effects::default();
        let expr: *const Expr = &self.expr;
        if !self.depth_first && depth >= self.mindepth {
            self.eval(expr, &entry, &mut effects)?;
            if self.quit {
                return Ok(());
            }
        }
        let descend = kind == Kind::Dir && !effects.prune && self.maxdepth.is_none_or(|max| depth < max);
        if descend {
            let reader = match std::fs::read_dir(phone) {
                Ok(reader) => reader,
                Err(_) => return decline("unreadable directory"),
            };
            for item in reader {
                let Ok(item) = item else { return decline("directory read failed") };
                let child_name = item.file_name();
                let child_name = child_name.as_encoded_bytes();
                let child_phone = item.path();
                let Ok(file_type) = item.file_type() else { return decline("entry type") };
                let child_kind = if file_type.is_dir() {
                    Kind::Dir
                } else if file_type.is_symlink() {
                    Kind::Link
                } else {
                    guest_type(&child_phone).unwrap_or(Kind::Other)
                };
                let mut child_shown = shown.to_vec();
                if !child_shown.ends_with(b"/") {
                    child_shown.push(b'/');
                }
                child_shown.extend_from_slice(child_name);
                self.visit(&child_shown, child_name, &child_phone, child_kind, depth + 1)?;
                if self.quit {
                    return Ok(());
                }
            }
        }
        if self.depth_first && depth >= self.mindepth {
            self.eval(expr, &entry, &mut effects)?;
        }
        Ok(())
    }
}

pub fn run(request: &Request, cancel: Cancel) -> Result<Answer, Answer> {
    if !request.c_locale() || request.env("POSIXLY_CORRECT").is_some() {
        return decline("locale");
    }
    let args = &request.argv;
    let mut pos = 0;
    while pos < args.len() && args[pos] == "-P" {
        pos += 1;
    }
    if pos < args.len() && matches!(args[pos].as_str(), "-H" | "-L" | "-D") || args.get(pos).is_some_and(|a| a.starts_with("-O")) {
        return decline("link or debug option");
    }
    let mut starts: Vec<&str> = Vec::new();
    while pos < args.len() {
        let arg = args[pos].as_str();
        if arg.starts_with('-') || matches!(arg, "(" | ")" | "!" | ",") {
            break;
        }
        starts.push(arg);
        pos += 1;
    }
    if starts.is_empty() {
        starts.push(".");
    }
    let rest = &args[pos..];
    let mut parser = Parser { args: rest, pos: 0, tests_seen: false, actions: false, maxdepth: None, mindepth: 0, depth_first: false };
    let mut expr = if rest.is_empty() { Expr::Const(true) } else { parser.or()? };
    if parser.pos != rest.len() {
        return decline("unparsed expression");
    }
    if parser.depth_first && contains_prune(&expr) {
        return decline("-prune with -depth");
    }
    if !parser.actions {
        expr = Expr::And(Box::new(expr), Box::new(Expr::Print(b'\n')));
    }
    let mut walk = Walk {
        expr,
        maxdepth: parser.maxdepth,
        mindepth: parser.mindepth,
        depth_first: parser.depth_first,
        out: Output::new(request.limit),
        quit: false,
        failed: false,
        cancel,
        entries: 0,
    };
    for start in starts {
        let (phone, kind) = request.resolve(start, false)?;
        let kind = match kind {
            Some(kind) => kind,
            None => {
                if !plain_name(start) {
                    return decline("name would be quoted");
                }
                walk.out.err(&format!("find: '{start}': No such file or directory\n"));
                walk.failed = true;
                continue;
            }
        };
        if kind == Kind::Other {
            return decline("starting point is a node");
        }
        // -name sees the last component without trailing slashes.
        let trimmed = start.trim_end_matches('/');
        let name = Path::new(trimmed).file_name().map(|n| n.as_encoded_bytes().to_vec()).unwrap_or_else(|| trimmed.as_bytes().to_vec());
        walk.visit(start.as_bytes(), &name, &phone, kind, 0)?;
        if walk.quit {
            break;
        }
    }
    let code = if walk.failed { 1 } else { 0 };
    walk.out.done(code)
}

fn contains_prune(expr: &Expr) -> bool {
    match expr {
        Expr::And(a, b) | Expr::Or(a, b) => contains_prune(a) || contains_prune(b),
        Expr::Not(a) => contains_prune(a),
        Expr::Prune => true,
        _ => false,
    }
}
