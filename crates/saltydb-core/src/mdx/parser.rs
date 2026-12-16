//! MDX lexer and recursive-descent parser.

use super::ast::*;
use crate::{Error, Result};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    /// Plain identifier or keyword.
    Word(Name),
    /// `[bracketed identifier]`
    Bracketed(Name),
    /// String literal; `true` when single-quoted.
    Str(String, bool),
    Num(f64),
    Sym(&'static str),
}

fn syntax(msg: impl Into<String>) -> Error {
    Error::Invalid(format!("MDX syntax error: {}", msg.into()))
}

/// The tokens of a text, each made when it is asked for: from the bytes of
/// the text, with nothing kept of what was read. (The text was copied a
/// character to four bytes and listed whole as tokens before the first was
/// parsed: a query naming 400,000 members, 13 MB, took 313 MB beside its text
/// to parse, of which its tree is 98 MB.)
struct Lexer<'a> {
    /// The text, as the names read from it hold it.
    text: &'a Arc<str>,
    src: &'a str,
    /// Where the next token is looked for, in bytes.
    at: usize,
    /// The same counted in characters: what a message says a position is.
    chars: usize,
}

impl<'a> Lexer<'a> {
    fn new(text: &'a Arc<str>) -> Self {
        Lexer { text, src: text, at: 0, chars: 0 }
    }

    /// The character at a place in the text. (Nearly all of a query is
    /// ASCII: a byte of it is its character.)
    #[inline]
    fn char_at(&self, at: usize) -> Option<char> {
        match self.src.as_bytes().get(at) {
            Some(b) if b.is_ascii() => Some(char::from(*b)),
            Some(_) => self.src[at..].chars().next(),
            None => None,
        }
    }

    #[inline]
    fn cur(&self) -> Option<char> {
        self.char_at(self.at)
    }

    #[inline]
    fn second(&self) -> Option<char> {
        self.char_at(self.at + self.cur()?.len_utf8())
    }

    #[inline]
    fn bump(&mut self) {
        if let Some(c) = self.cur() {
            self.at += c.len_utf8();
            self.chars += 1;
        }
    }

    /// The next token and the position of its first character; `None` at
    /// the end of the text.
    fn next(&mut self) -> Result<Option<(usize, Tok)>> {
        const SYMS: [&str; 20] =
            ["<>", "<=", ">=", "||", "(", ")", "{", "}", ",", ".", ":", "+", "-", "*", "/", "^", "=", "<", ">", "&"];
        loop {
            let Some(ch) = self.cur() else { return Ok(None) };
            if ch.is_whitespace() {
                self.bump();
                continue;
            }
            // Comments: -- ..., // ..., /* ... */
            let next = self.second();
            if (ch == '-' && next == Some('-')) || (ch == '/' && next == Some('/')) {
                while self.cur().is_some_and(|c| c != '\n') {
                    self.bump();
                }
                continue;
            }
            if ch == '/' && next == Some('*') {
                self.bump();
                self.bump();
                match self.src[self.at..].find("*/") {
                    Some(end) => {
                        self.chars += self.src[self.at..self.at + end].chars().count() + 2;
                        self.at += end + 2;
                    }
                    None => {
                        self.chars += self.src[self.at..].chars().count();
                        self.at = self.src.len();
                    }
                }
                continue;
            }
            let (start, from) = (self.chars, self.at);
            if ch == '[' || ch == '\'' || ch == '"' {
                // (A closing character twice is the character once.)
                let q = if ch == '[' { ']' } else { ch };
                // (What is between is a range of the text as it stands; a
                // string is made of it at the first doubled character.)
                let mut s: Option<String> = None;
                self.bump();
                let body = self.at;
                let end = loop {
                    match self.cur() {
                        None if ch == '[' => return Err(syntax(format!("unterminated identifier at {start}"))),
                        None => return Err(syntax(format!("unterminated string at {start}"))),
                        Some(x) if x == q => {
                            let end = self.at;
                            self.bump();
                            if self.cur() != Some(q) {
                                break end;
                            }
                            s.get_or_insert_with(|| self.src[body..end].to_string()).push(q);
                            self.bump();
                        }
                        Some(_) => {
                            // (Up to the next closing character at once.)
                            let rest = &self.src[self.at..];
                            let run = rest.find(q).unwrap_or(rest.len());
                            if let Some(s) = &mut s {
                                s.push_str(&rest[..run]);
                            }
                            self.chars += rest[..run].chars().count();
                            self.at += run;
                        }
                    }
                };
                let tok = match (ch, s) {
                    ('[', Some(s)) => Tok::Bracketed(Name::from(s)),
                    ('[', None) => Tok::Bracketed(Name::within(self.text, body, end - body)),
                    (_, s) => Tok::Str(s.unwrap_or_else(|| self.src[body..end].to_string()), ch == '\x27'),
                };
                return Ok(Some((start, tok)));
            }
            if ch.is_ascii_digit() || (ch == '.' && next.is_some_and(|d| d.is_ascii_digit())) {
                while self.cur().is_some_and(|c| c.is_ascii_digit() || c == '.') {
                    self.bump();
                }
                if matches!(self.cur(), Some('e' | 'E')) {
                    // (All of an exponent is ASCII: looked at as bytes.)
                    let b = &self.src.as_bytes()[self.at + 1..];
                    let sign = usize::from(matches!(b.first(), Some(b'+' | b'-')));
                    let digits = b[sign..].iter().take_while(|d| d.is_ascii_digit()).count();
                    if digits > 0 {
                        self.at += 1 + sign + digits;
                        self.chars += 1 + sign + digits;
                    }
                }
                let text = &self.src[from..self.at];
                let n = text.parse().map_err(|_| syntax(format!("bad number {text}")))?;
                return Ok(Some((start, Tok::Num(n))));
            }
            if ch.is_alphabetic() || ch == '_' || ch == '$' || ch == '@' {
                // (The first character is the word's whatever follows: an `@`,
                // which no word goes on with, was looked at again and again,
                // a word of nothing listed each time until memory ran out.)
                self.bump();
                while self.cur().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '$') {
                    self.bump();
                }
                return Ok(Some((start, Tok::Word(Name::within(self.text, from, self.at - from)))));
            }
            // (Two-character symbols first; all symbols are ASCII.)
            if let Some(s) = SYMS.iter().find(|s| {
                let b = s.as_bytes();
                ch == char::from(b[0]) && (b.len() == 1 || next == Some(char::from(b[1])))
            }) {
                self.at += s.len();
                self.chars += s.len();
                return Ok(Some((start, Tok::Sym(s))));
            }
            return Err(syntax(format!("unexpected character '{ch}' at position {start}")));
        }
    }
}

/// Every token of a text.
#[cfg(test)]
fn lex(src: &str) -> Result<Vec<(usize, Tok)>> {
    let text = Arc::from(src);
    let mut lexer = Lexer::new(&text);
    let mut out = Vec::new();
    while let Some(token) = lexer.next()? {
        out.push(token);
    }
    Ok(out)
}

/// Properties/methods that may follow a `.` without parentheses.
const PROPERTIES: &[&str] = &[
    "members",
    "allmembers",
    "children",
    "parent",
    "firstchild",
    "lastchild",
    "nextmember",
    "prevmember",
    "firstsibling",
    "lastsibling",
    "siblings",
    "name",
    "uniquename",
    "caption",
    "level",
    "levels",
    "ordinal",
    "value",
    "count",
    "currentmember",
    "defaultmember",
    "dimension",
    "hierarchy",
    "current",
    "item",
    "lag",
    "lead",
    "properties",
    "ancestors",
];

/// The cell properties `CELL PROPERTIES` accepts.
const CELL_PROPERTIES: [&str; 16] = [
    "ACTION_TYPE",
    "BACK_COLOR",
    "CELL_EVALUATION_LIST",
    "CELL_ORDINAL",
    "FONT_FLAGS",
    "FONT_NAME",
    "FONT_SIZE",
    "FORE_COLOR",
    "FORMAT",
    "FORMAT_STRING",
    "FORMATTED_VALUE",
    "LANGUAGE",
    "NON_EMPTY_BEHAVIOR",
    "SOLVE_ORDER",
    "UPDATEABLE",
    "VALUE",
];

/// How many tokens the parser looks at before it takes one (the next and
/// two after it).
const AHEAD: usize = 3;

struct P<'a> {
    lexer: Lexer<'a>,
    /// The tokens not taken yet that were read: `AHEAD` of them, fewer at
    /// the end of the text or before what the lexer refused.
    t: std::collections::VecDeque<(usize, Tok)>,
    /// What the lexer refused: the text ends there for the parser, and the
    /// refusal is the answer whatever the parser made of the rest.
    refused: Option<Error>,
    /// How deep the expression being read is nested.
    depth: usize,
    /// How many operators deep the expression just read is: the operators
    /// stacked on its deepest operand.
    height: usize,
}

/// The deepest expressions nest (parentheses, braces, function arguments,
/// unary operators): a query must not be able to take the thread's stack,
/// which ends the server. (A debug build overflows a 2 MB stack at about 100;
/// real queries nest a few levels.)
// (The stack grows as the text is read; the tree is then as deep as a row
// of operators may be long. At 64 a ladder of a hundred `IIF`s was refused.)
const MAX_NESTING: usize = 512;

/// The most operators stacked on one operand (`a + b + c + ...` stacks one
/// per `+` on `a`): the tree of such a chain is as deep as it is long, and
/// a query walked, copied and dropped a level at a time must not be able to
/// take the thread's stack.
const MAX_CHAIN: usize = 500;

impl<'a> P<'a> {
    fn new(text: &'a Arc<str>) -> Self {
        let mut p = P {
            lexer: Lexer::new(text),
            t: std::collections::VecDeque::with_capacity(AHEAD),
            refused: None,
            depth: 0,
            height: 0,
        };
        p.fill();
        p
    }

    fn fill(&mut self) {
        while self.t.len() < AHEAD && self.refused.is_none() {
            match self.lexer.next() {
                Ok(Some(token)) => self.t.push_back(token),
                Ok(None) => break,
                Err(e) => self.refused = Some(e),
            }
        }
    }

    /// Takes the next token.
    fn bump(&mut self) -> Option<Tok> {
        let taken = self.t.pop_front().map(|(_, t)| t);
        self.fill();
        taken
    }

    /// What was parsed, unless the lexer refuses the text anywhere: also
    /// after the place the parser stopped at, as when the tokens were all
    /// made first.
    fn checked<T>(mut self, parsed: Result<T>) -> Result<T> {
        while self.refused.is_none() {
            match self.lexer.next() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => self.refused = Some(e),
            }
        }
        match self.refused {
            Some(e) => Err(e),
            None => parsed,
        }
    }

    fn peek(&self) -> Option<&Tok> {
        self.t.front().map(|(_, t)| t)
    }

    fn peek_at(&self, n: usize) -> Option<&Tok> {
        debug_assert!(n < AHEAD);
        self.t.get(n).map(|(_, t)| t)
    }

    fn pos(&self) -> String {
        match self.t.front() {
            Some((p, _)) => format!("position {p}"),
            None => "end of query".into(),
        }
    }

    fn is_word(&self, w: &str) -> bool {
        matches!(self.peek(), Some(Tok::Word(x)) if x.eq_ignore_ascii_case(w))
    }

    fn is_sym(&self, s: &str) -> bool {
        matches!(self.peek(), Some(Tok::Sym(x)) if *x == s)
    }

    fn eat_word(&mut self, w: &str) -> bool {
        if self.is_word(w) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn eat_sym(&mut self, s: &str) -> bool {
        if self.is_sym(s) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect_word(&mut self, w: &str) -> Result<()> {
        if self.eat_word(w) {
            Ok(())
        } else {
            Err(syntax(format!("expected {w} at {}", self.pos())))
        }
    }

    fn expect_sym(&mut self, s: &str) -> Result<()> {
        if self.eat_sym(s) {
            Ok(())
        } else {
            Err(syntax(format!("expected '{s}' at {}", self.pos())))
        }
    }

    fn id_part(&mut self) -> Result<IdPart> {
        // (The name is taken, not copied.)
        if !matches!(self.peek(), Some(Tok::Bracketed(_) | Tok::Word(_))) {
            return Err(syntax(format!("expected an identifier at {}", self.pos())));
        }
        match self.bump() {
            Some(Tok::Bracketed(name)) => Ok(IdPart::new(name, true)),
            Some(Tok::Word(name)) => Ok(IdPart::new(name, false)),
            _ => unreachable!("looked at above"),
        }
    }

    /// The parts of an identifier, in a list of their number: three most
    /// often (a dimension, a hierarchy, an element).
    fn parts_of(first: IdPart) -> Vec<IdPart> {
        let mut parts = Vec::with_capacity(3);
        parts.push(first);
        parts
    }

    fn id_path(&mut self) -> Result<Vec<IdPart>> {
        let mut parts = Self::parts_of(self.id_part()?);
        while self.is_sym(".") && matches!(self.peek_at(1), Some(Tok::Bracketed(_) | Tok::Word(_))) {
            self.bump();
            parts.push(self.id_part()?);
        }
        Ok(parts)
    }

    fn query(&mut self) -> Result<Query> {
        let mut with = Vec::new();
        if self.eat_word("WITH") {
            loop {
                if self.eat_word("MEMBER") {
                    let path = self.id_path()?;
                    self.expect_word("AS")?;
                    let expr = self.formula()?;
                    let (mut solve_order, mut format_string) = (0, None);
                    while self.eat_sym(",") {
                        let prop = self.id_part()?.name.to_ascii_uppercase();
                        self.expect_sym("=")?;
                        let v = self.expr()?;
                        match (prop.as_str(), v) {
                            ("SOLVE_ORDER", Expr::Number(n)) => solve_order = n as i64,
                            ("SOLVE_ORDER", Expr::Unary { op: UnOp::Neg, expr }) => {
                                if let Expr::Number(n) = *expr {
                                    solve_order = -(n as i64)
                                }
                            }
                            // (No format: the default one.)
                            ("FORMAT_STRING", Expr::Str(s)) => format_string = Some(s).filter(|s| !s.is_empty()),
                            _ => {} // other calculated member properties are accepted and ignored
                        }
                    }
                    with.push(WithItem::Member { path, expr, solve_order, format_string });
                } else if self.eat_word("SET") {
                    let path = self.id_path()?;
                    self.expect_word("AS")?;
                    let expr = self.formula()?;
                    let name = path.last().map(|p| p.name.to_string()).unwrap_or_default();
                    with.push(WithItem::Set { name, expr });
                } else {
                    break;
                }
            }
        }
        self.expect_word("SELECT")?;
        let mut axes = Vec::new();
        if !self.is_word("FROM") {
            loop {
                let non_empty = if self.is_word("NON") {
                    self.bump();
                    self.expect_word("EMPTY")?;
                    true
                } else {
                    false
                };
                let ignore_bad_tuples = self.is_word(crate::compat::IGNORE_BAD_TUPLES);
                if ignore_bad_tuples {
                    self.bump();
                }
                let set = self.expr()?;
                let properties = self.dimension_properties()?;
                self.expect_word("ON")?;
                let ordinal = self.axis_name()?;
                axes.push(Axis { ordinal, non_empty, ignore_bad_tuples, set, properties });
                if !self.eat_sym(",") {
                    break;
                }
            }
        }
        self.expect_word("FROM")?;
        let cube_path = self.id_path()?;
        let cube = match cube_path.as_slice() {
            [c] => CubeRef { database: None, cube: c.name.to_string() },
            [d, c] => CubeRef { database: Some(d.name.to_string()), cube: c.name.to_string() },
            _ => return Err(syntax("FROM expects [cube] or [database].[cube]")),
        };
        let slicer = if self.eat_word("WHERE") { Some(self.expr()?) } else { None };
        let slicer_properties = self.dimension_properties()?;
        let mut cell_properties = None;
        if self.eat_word("CELL") {
            self.expect_word("PROPERTIES")?;
            let mut props = Vec::new();
            loop {
                let at = self.pos();
                let name = match self.id_part()? {
                    part if !part.bracketed() => part.name.to_ascii_uppercase(),
                    IdPart { name } => return Err(syntax(format!("'{name}' is not a cell property ({at})"))),
                };
                if !CELL_PROPERTIES.contains(&name.as_str()) {
                    return Err(syntax(format!("'{name}' is not a cell property ({at})")));
                }
                props.push(name);
                if !self.eat_sym(",") {
                    break;
                }
            }
            cell_properties = Some(props);
        }
        if self.peek().is_some() {
            return Err(syntax(format!("unexpected input at {}", self.pos())));
        }
        axes.sort_by_key(|a| a.ordinal);
        for (i, a) in axes.iter().enumerate() {
            if a.ordinal != i {
                return Err(syntax("axes must be numbered consecutively from 0 (COLUMNS, ROWS, PAGES, ...)"));
            }
        }
        Ok(Query { with, axes, cube, slicer, slicer_properties, cell_properties })
    }

    /// `[DIMENSION] PROPERTIES p, ...`
    fn dimension_properties(&mut self) -> Result<Option<Vec<Vec<IdPart>>>> {
        if self.is_word("DIMENSION")
            && matches!(self.peek_at(1), Some(Tok::Word(w)) if w.eq_ignore_ascii_case("PROPERTIES"))
        {
            self.bump();
        } else if !self.is_word("PROPERTIES") {
            return Ok(None);
        }
        self.expect_word("PROPERTIES")?;
        let mut props = Vec::new();
        loop {
            props.push(self.id_path()?);
            if !self.eat_sym(",") {
                break;
            }
        }
        Ok(Some(props))
    }

    /// A WITH formula: an expression or a quoted expression ('...').
    fn formula(&mut self) -> Result<Expr> {
        if let Some(Tok::Str(s, true)) = self.peek().cloned() {
            // Old-style quoted formula; only if the whole formula is the string.
            if matches!(self.peek_at(1), None | Some(Tok::Sym(",")) | Some(Tok::Word(_))) {
                let followed_by_kw = match self.peek_at(1) {
                    Some(Tok::Word(w)) => {
                        let w = w.to_ascii_uppercase();
                        matches!(w.as_str(), "MEMBER" | "SET" | "SELECT")
                    }
                    _ => true,
                };
                if followed_by_kw {
                    self.bump();
                    return parse_expression(&s);
                }
            }
        }
        self.expr()
    }

    fn axis_name(&mut self) -> Result<usize> {
        let t = self.peek().cloned();
        self.bump();
        Ok(match t {
            Some(Tok::Num(n)) => n as usize,
            Some(Tok::Word(w)) => match w.to_ascii_uppercase().as_str() {
                "COLUMNS" => 0,
                "ROWS" => 1,
                "PAGES" => 2,
                "SECTIONS" => 3,
                "CHAPTERS" => 4,
                "AXIS" => {
                    self.expect_sym("(")?;
                    let n = match self.peek().cloned() {
                        Some(Tok::Num(n)) => n as usize,
                        _ => return Err(syntax("AXIS() expects a number")),
                    };
                    self.bump();
                    self.expect_sym(")")?;
                    n
                }
                other => return Err(syntax(format!("unknown axis {other}"))),
            },
            _ => return Err(syntax("expected an axis name")),
        })
    }

    pub fn expr(&mut self) -> Result<Expr> {
        self.nested(Self::or)
    }

    /// Reads one level deeper (refused past `MAX_NESTING`).
    fn nested(&mut self, f: impl FnOnce(&mut Self) -> Result<Expr>) -> Result<Expr> {
        if self.depth >= MAX_NESTING {
            return Err(syntax(format!("the expression is nested too deeply at {}", self.pos())));
        }
        self.depth += 1;
        let outer = std::mem::take(&mut self.height);
        let e = crate::with_stack(|| f(self));
        self.height = self.height.max(outer);
        self.depth -= 1;
        e
    }

    /// Reads the right operand of an operator whose left one is `h`
    /// operators deep, and counts the operator (refused past `MAX_CHAIN`).
    fn right(&mut self, h: &mut usize, f: impl FnOnce(&mut Self) -> Result<Expr>) -> Result<Expr> {
        self.height = 0;
        let e = f(self)?;
        *h = (*h).max(self.height);
        self.height = *h;
        self.deeper()?;
        *h = self.height;
        Ok(e)
    }

    /// Counts one more operator on the expression just read.
    fn deeper(&mut self) -> Result<()> {
        self.height += 1;
        if self.height > MAX_CHAIN {
            return Err(syntax(format!("the expression has too many operators in a row at {}", self.pos())));
        }
        Ok(())
    }

    fn or(&mut self) -> Result<Expr> {
        let mut l = self.and()?;
        let mut h = self.height;
        loop {
            let op = if self.eat_word("OR") {
                BinOp::Or
            } else if self.eat_word("XOR") {
                BinOp::Xor
            } else {
                break;
            };
            l = Expr::Binary { op, left: Box::new(l), right: Box::new(self.right(&mut h, Self::and)?) };
        }
        Ok(l)
    }

    fn and(&mut self) -> Result<Expr> {
        let mut l = self.not()?;
        let mut h = self.height;
        while self.eat_word("AND") {
            l = Expr::Binary { op: BinOp::And, left: Box::new(l), right: Box::new(self.right(&mut h, Self::not)?) };
        }
        Ok(l)
    }

    fn not(&mut self) -> Result<Expr> {
        if self.eat_word("NOT") {
            return Ok(Expr::Unary { op: UnOp::Not, expr: Box::new(self.nested(Self::not)?) });
        }
        self.cmp()
    }

    fn cmp(&mut self) -> Result<Expr> {
        let l = self.add()?;
        let mut h = self.height;
        if self.eat_word("IS") {
            let what = self.right(&mut h, Self::add)?;
            return Ok(Expr::Is { expr: Box::new(l), what: Box::new(what) });
        }
        let op = match self.peek() {
            Some(Tok::Sym("=")) => BinOp::Eq,
            Some(Tok::Sym("<>")) => BinOp::Ne,
            Some(Tok::Sym("<")) => BinOp::Lt,
            Some(Tok::Sym("<=")) => BinOp::Le,
            Some(Tok::Sym(">")) => BinOp::Gt,
            Some(Tok::Sym(">=")) => BinOp::Ge,
            _ => return Ok(l),
        };
        self.bump();
        Ok(Expr::Binary { op, left: Box::new(l), right: Box::new(self.right(&mut h, Self::add)?) })
    }

    fn add(&mut self) -> Result<Expr> {
        let mut l = self.mul()?;
        let mut h = self.height;
        loop {
            let op = match self.peek() {
                Some(Tok::Sym("+")) => BinOp::Add,
                Some(Tok::Sym("-")) => BinOp::Sub,
                Some(Tok::Sym("||")) | Some(Tok::Sym("&")) => BinOp::Concat,
                _ => break,
            };
            self.bump();
            l = Expr::Binary { op, left: Box::new(l), right: Box::new(self.right(&mut h, Self::mul)?) };
        }
        Ok(l)
    }

    /// Powers group to the left, and a sign before a number is its own
    /// (`-2 ^ 2` is 4).
    fn pow(&mut self) -> Result<Expr> {
        let mut l = self.unary()?;
        let mut h = self.height;
        while self.eat_sym("^") {
            l = Expr::Binary { op: BinOp::Pow, left: Box::new(l), right: Box::new(self.right(&mut h, Self::unary)?) };
        }
        Ok(l)
    }

    fn mul(&mut self) -> Result<Expr> {
        let mut l = self.pow()?;
        let mut h = self.height;
        loop {
            let op = match self.peek() {
                Some(Tok::Sym("*")) => BinOp::Mul,
                Some(Tok::Sym("/")) => BinOp::Div,
                _ => break,
            };
            self.bump();
            l = Expr::Binary { op, left: Box::new(l), right: Box::new(self.right(&mut h, Self::pow)?) };
        }
        Ok(l)
    }

    fn unary(&mut self) -> Result<Expr> {
        if self.eat_sym("-") {
            return Ok(Expr::Unary { op: UnOp::Neg, expr: Box::new(self.nested(Self::unary)?) });
        }
        if self.eat_sym("+") {
            return self.nested(Self::unary);
        }
        self.range()
    }

    fn range(&mut self) -> Result<Expr> {
        let l = self.postfix()?;
        if self.eat_sym(":") {
            let r = self.postfix()?;
            return Ok(Expr::Range(Box::new(l), Box::new(r)));
        }
        Ok(l)
    }

    fn args(&mut self) -> Result<Vec<Expr>> {
        self.expect_sym("(")?;
        let mut args = Vec::new();
        if !self.is_sym(")") {
            loop {
                // Empty arguments (`f(a, , b)`) are allowed.
                if self.is_sym(",") || self.is_sym(")") {
                    args.push(Expr::Null);
                } else {
                    args.push(self.expr()?);
                }
                if !self.eat_sym(",") {
                    break;
                }
            }
        }
        self.expect_sym(")")?;
        args.shrink_to_fit();
        Ok(args)
    }

    fn postfix(&mut self) -> Result<Expr> {
        let mut e = self.primary()?;
        while self.is_sym(".") {
            self.bump();
            // `[cube].(tuple)`
            if self.is_sym("(") {
                let (database, cube) = match &e {
                    Expr::Id(parts) if parts.len() == 1 => (None, parts[0].name.to_string()),
                    Expr::Id(parts) if parts.len() == 2 => (Some(parts[0].name.to_string()), parts[1].name.to_string()),
                    _ => return Err(syntax(format!("expected a cube name before .( at {}", self.pos()))),
                };
                let items = self.args()?;
                e = Expr::CubeTuple { cube: Box::new(CubeRef { database, cube }), items };
                continue;
            }
            let part = self.id_part()?;
            if self.is_sym("(") {
                let args = self.args()?;
                self.deeper()?;
                e = Expr::Method {
                    target: Box::new(e),
                    name: (*part.name).into(),
                    args: Some(args.into_boxed_slice()),
                };
            } else if !part.bracketed() && PROPERTIES.iter().any(|p| p.eq_ignore_ascii_case(&part.name)) {
                self.deeper()?;
                e = Expr::Method { target: Box::new(e), name: (*part.name).into(), args: None };
            } else {
                // A further name segment, e.g. ([Dim].[Hier]).[Member] or a method result path.
                match e {
                    Expr::Id(mut parts) => {
                        parts.reserve_exact(1);
                        parts.push(part);
                        e = Expr::Id(parts);
                    }
                    other => {
                        self.deeper()?;
                        e = Expr::Method { target: Box::new(other), name: (*part.name).into(), args: None };
                    }
                }
            }
        }
        Ok(e)
    }

    fn primary(&mut self) -> Result<Expr> {
        let t = self.peek().cloned();
        match t {
            Some(Tok::Num(n)) => {
                self.bump();
                Ok(Expr::Number(n))
            }
            Some(Tok::Str(s, _)) => {
                self.bump();
                Ok(Expr::Str(s))
            }
            Some(Tok::Sym("(")) => {
                self.bump();
                // `()`: the empty tuple (an axis without dimensions).
                if self.eat_sym(")") {
                    return Ok(Expr::Tuple(Vec::new()));
                }
                let mut items = vec![self.expr()?];
                while self.eat_sym(",") {
                    items.push(self.expr()?);
                }
                self.expect_sym(")")?;
                Ok(if items.len() == 1 {
                    items.pop().unwrap()
                } else {
                    items.shrink_to_fit();
                    Expr::Tuple(items)
                })
            }
            Some(Tok::Sym("{")) => {
                self.bump();
                let mut items = Vec::new();
                if !self.is_sym("}") {
                    loop {
                        items.push(self.expr()?);
                        if !self.eat_sym(",") {
                            break;
                        }
                    }
                }
                self.expect_sym("}")?;
                // (No room kept for members that do not come: a long list
                // grown by doubling held up to twice its members.)
                items.shrink_to_fit();
                Ok(Expr::Set(items))
            }
            Some(Tok::Word(w)) if w.eq_ignore_ascii_case("NULL") => {
                self.bump();
                Ok(Expr::Null)
            }
            Some(Tok::Word(w)) if w.eq_ignore_ascii_case("CASE") => {
                self.bump();
                let operand = if self.is_word("WHEN") { None } else { Some(Box::new(self.expr()?)) };
                let mut whens = Vec::new();
                while self.eat_word("WHEN") {
                    let c = self.expr()?;
                    self.expect_word("THEN")?;
                    whens.push((c, self.expr()?));
                }
                let otherwise = if self.eat_word("ELSE") { Some(Box::new(self.expr()?)) } else { None };
                self.expect_word("END")?;
                Ok(Expr::Case { operand, whens, otherwise })
            }
            Some(Tok::Word(w)) if matches!(self.peek_at(1), Some(Tok::Sym("("))) => {
                self.bump();
                let args = self.args()?;
                Ok(Expr::Call { name: w.to_string().into(), args })
            }
            Some(Tok::Word(_)) | Some(Tok::Bracketed(_)) => {
                let mut parts = Self::parts_of(self.id_part()?);
                // Only bracketed / plain name parts that are not properties join
                // the identifier; properties and methods are handled in postfix.
                while self.is_sym(".") {
                    match self.peek_at(1) {
                        Some(Tok::Bracketed(_)) => {
                            self.bump();
                            parts.push(self.id_part()?);
                        }
                        Some(Tok::Word(w))
                            if !PROPERTIES.contains(&w.to_ascii_lowercase().as_str())
                                && !matches!(self.peek_at(2), Some(Tok::Sym("("))) =>
                        {
                            self.bump();
                            parts.push(self.id_part()?);
                        }
                        _ => break,
                    }
                }
                parts.shrink_to_fit();
                Ok(Expr::Id(parts))
            }
            _ => Err(syntax(format!("unexpected token at {}", self.pos()))),
        }
    }
}

/// Parses a complete MDX `SELECT` statement.
pub fn parse_query(src: &str) -> Result<Query> {
    parse_query_of(&Arc::from(src))
}

/// The same of a text that is shared: the names of the query are places in
/// it, and hold it while they are kept. (A text of many megabytes is handed
/// over so, not copied for its names.)
pub fn parse_query_of(text: &Arc<str>) -> Result<Query> {
    let mut p = P::new(text);
    let parsed = p.query();
    p.checked(parsed)
}

/// Parses a standalone MDX expression (e.g. a set expression).
pub fn parse_expression(src: &str) -> Result<Expr> {
    let text = Arc::from(src);
    let mut p = P::new(&text);
    let parsed = p.expr().and_then(|e| match p.peek() {
        Some(_) => Err(syntax(format!("unexpected input at {}", p.pos()))),
        None => Ok(e),
    });
    p.checked(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every text is read to its end or refused: no character is looked
    /// at twice. (An `@` where no word follows it never was passed: the
    /// query `{@S]}` on an axis took all the memory there was.)
    #[test]
    fn any_text_is_read_to_its_end() {
        assert!(parse_query("SELECT {@S]} ON 0 FROM [c]").is_err());
        assert!(lex("@").is_ok_and(|t| t.len() == 1));
        assert!(lex("@@ @a$ _ $").is_ok_and(|t| t.len() == 5));
        let alphabet: Vec<char> = "@$_.[]{}()'\"!,;:*/+-<>=&|^%#~?\\ \t\n09eEaZ\u{e9}\u{2603}\u{0}".chars().collect();
        let mut seed = 0x1234_5678_9ABC_DEFFu64;
        for _ in 0..20_000 {
            let mut text = String::new();
            for _ in 0..1 + seed % 24 {
                seed = crate::xorshift(seed);
                text.push(alphabet[(seed % alphabet.len() as u64) as usize]);
            }
            // (More tokens than characters: one was read twice.)
            if let Ok(tokens) = lex(&text) {
                assert!(tokens.len() <= text.chars().count(), "{text:?}");
            }
            let _ = parse_query(&text);
            let _ = parse_expression(&text);
            let _ = parse_query(&format!("SELECT {{{text}}} ON 0 FROM [c]"));
        }
    }

    /// The tokens of a text made all at once from its characters, as they
    /// were before they were made one at a time: what the lexer is held to.
    fn lex_whole(src: &str) -> Result<Vec<(usize, Tok)>> {
        let c: Vec<char> = src.chars().collect();
        let mut out = Vec::new();
        let mut i = 0;
        const SYMS: [&str; 20] =
            ["<>", "<=", ">=", "||", "(", ")", "{", "}", ",", ".", ":", "+", "-", "*", "/", "^", "=", "<", ">", "&"];
        while i < c.len() {
            let ch = c[i];
            if ch.is_whitespace() {
                i += 1;
                continue;
            }
            // Comments: -- ..., // ..., /* ... */
            if (ch == '-' && c.get(i + 1) == Some(&'-')) || (ch == '/' && c.get(i + 1) == Some(&'/')) {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            if ch == '/' && c.get(i + 1) == Some(&'*') {
                i += 2;
                while i + 1 < c.len() && !(c[i] == '*' && c[i + 1] == '/') {
                    i += 1;
                }
                i += 2;
                continue;
            }
            let start = i;
            if ch == '[' {
                let mut s = String::new();
                i += 1;
                loop {
                    match c.get(i) {
                        None => return Err(syntax(format!("unterminated identifier at {start}"))),
                        Some(']') if c.get(i + 1) == Some(&']') => {
                            s.push(']');
                            i += 2;
                        }
                        Some(']') => {
                            i += 1;
                            break;
                        }
                        Some(x) => {
                            s.push(*x);
                            i += 1;
                        }
                    }
                }
                out.push((start, Tok::Bracketed(s.into())));
                continue;
            }
            if ch == '\'' || ch == '"' {
                let q = ch;
                let mut s = String::new();
                i += 1;
                loop {
                    match c.get(i) {
                        None => return Err(syntax(format!("unterminated string at {start}"))),
                        Some(x) if *x == q && c.get(i + 1) == Some(&q) => {
                            s.push(q);
                            i += 2;
                        }
                        Some(x) if *x == q => {
                            i += 1;
                            break;
                        }
                        Some(x) => {
                            s.push(*x);
                            i += 1;
                        }
                    }
                }
                out.push((start, Tok::Str(s, q == '\x27')));
                continue;
            }
            if ch.is_ascii_digit() || (ch == '.' && c.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
                while i < c.len() && (c[i].is_ascii_digit() || c[i] == '.') {
                    i += 1;
                }
                if i < c.len() && (c[i] == 'e' || c[i] == 'E') {
                    let save = i;
                    i += 1;
                    if i < c.len() && (c[i] == '+' || c[i] == '-') {
                        i += 1;
                    }
                    if i < c.len() && c[i].is_ascii_digit() {
                        while i < c.len() && c[i].is_ascii_digit() {
                            i += 1;
                        }
                    } else {
                        i = save;
                    }
                }
                let text: String = c[start..i].iter().collect();
                out.push((start, Tok::Num(text.parse().map_err(|_| syntax(format!("bad number {text}")))?)));
                continue;
            }
            if ch.is_alphabetic() || ch == '_' || ch == '$' || ch == '@' {
                // (The first character is the word's whatever follows: an `@`,
                // which no word goes on with, was looked at again and again,
                // a word of nothing listed each time until memory ran out.)
                i += 1;
                while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_' || c[i] == '$') {
                    i += 1;
                }
                out.push((start, Tok::Word(c[start..i].iter().collect::<String>().into())));
                continue;
            }
            // (Two-character symbols first; all symbols are ASCII.)
            let next = c.get(i + 1).copied();
            if let Some(s) = SYMS.iter().find(|s| {
                let b = s.as_bytes();
                ch == char::from(b[0]) && (b.len() == 1 || next == Some(char::from(b[1])))
            }) {
                out.push((start, Tok::Sym(s)));
                i += s.len();
                continue;
            }
            return Err(syntax(format!("unexpected character '{ch}' at position {start}")));
        }
        Ok(out)
    }

    /// The tokens made one at a time are the tokens made at once, with the
    /// same positions (counted in characters, also after letters of several
    /// bytes), and a text refused is refused with the same words.
    #[test]
    fn tokens_made_as_asked_for_are_the_tokens_made_at_once() {
        let same = |text: &str| match (lex(text), lex_whole(text)) {
            (Ok(a), Ok(b)) => assert_eq!(a, b, "{text:?}"),
            (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string(), "{text:?}"),
            (a, b) => panic!("{text:?}: {a:?} against {b:?}"),
        };
        for text in [
            "SELECT {[a].[b]]c], [\u{e9}t\u{e9}].[\u{2603}]} ON 0 FROM [c] -- end",
            "\u{e9} /* \u{2603} */ 'it''s' \"a\"\"b\" 1.5e+3 2e 3e- .5 1..2 <> <= || x$y @z // \u{e9}\n+",
            "/* never closed \u{e9}",
            "/*/ [a",
            "\u{e9} 'open",
            "\u{2603}\u{2603} [open]]",
            "a \u{e9}\u{e9} #",
            "1e5.e 12.3.4 9e99999",
        ] {
            same(text);
        }
        let alphabet: Vec<char> = "@$_.[]{}()'\"!,;:*/+-<>=&|^%#~?\\ \t\n09eEaZ\u{e9}\u{2603}\u{0}".chars().collect();
        let mut seed = 0x0BAD_5EED_1234_5678u64;
        for _ in 0..40_000 {
            let mut text = String::new();
            for _ in 0..1 + seed % 30 {
                seed = crate::xorshift(seed);
                text.push(alphabet[(seed % alphabet.len() as u64) as usize]);
            }
            same(&text);
        }
    }

    /// What the lexer refuses is the answer wherever it is in the text: also
    /// after a place the parser refuses first, as when every token was made
    /// before any was parsed.
    #[test]
    fn a_character_refused_is_said_before_what_the_parser_refuses() {
        let said = |text: &str| parse_query(text).unwrap_err().to_string();
        assert!(said("SELECT ) ON 0 FROM [c] WHERE #").contains("unexpected character '#' at position 29"));
        assert!(said("SELECT {[a]} ON 0 FROM [c] [open").contains("unterminated identifier at 27"));
        assert!(said("SELECT {[\u{e9}]} ON 0 FROM [c] WHERE ~").contains("unexpected character '~' at position 33"));
        assert!(parse_expression("{[a]} } 'open").unwrap_err().to_string().contains("unterminated string at 8"));
        // (And without one, what the parser refuses.)
        assert!(said("SELECT ) ON 0 FROM [c]").contains("position 7"));
    }

    /// The parser holds the tokens it looks at and no more, however long
    /// the text.
    #[test]
    fn the_parser_holds_a_few_tokens_of_a_long_text() {
        let names: Vec<String> = (0..5_000).map(|i| format!("[d].[h].[e{i}]")).collect();
        let text = format!("{{{}}}", names.join(","));
        let shared: Arc<str> = Arc::from(text.as_str());
        let mut p = P::new(&shared);
        let mut most = p.t.len();
        while p.bump().is_some() {
            most = most.max(p.t.len());
        }
        assert_eq!(most, AHEAD);
        let Expr::Set(members) = parse_expression(&text).unwrap() else { panic!("a set") };
        assert_eq!(members.len(), 5_000);
    }

    /// What a query keeps of a member it names: a node of 48 bytes, three
    /// parts of 24 and its names, in lists of their number. (A node was
    /// 72 bytes and a part 32, in lists grown by doubling: 246 bytes a
    /// member of a long list, of which 24 its names.)
    #[test]
    fn a_member_named_is_kept_in_little() {
        assert!(std::mem::size_of::<Expr>() <= 48, "{}", std::mem::size_of::<Expr>());
        assert!(std::mem::size_of::<IdPart>() <= 24, "{}", std::mem::size_of::<IdPart>());
        let names: Vec<String> = (0..1_000).map(|i| format!("[d].[h].[e{i}]")).collect();
        let text = format!("{{{}, ([a].[b], [c]), [x], f([y], 1, 2, 3, 4), [m]]n].[o].Children}}", names.join(","));
        fn exact(e: &Expr) {
            let list = |items: &Vec<Expr>| {
                assert_eq!(items.capacity(), items.len(), "{items:?}");
                items.iter().for_each(exact);
            };
            match e {
                Expr::Id(parts) => {
                    assert_eq!(parts.capacity(), parts.len(), "{parts:?}");
                    // (A name is held in its bytes: a box has no room beside them.)
                }
                Expr::Set(items) | Expr::Tuple(items) => list(items),
                Expr::Call { args, .. } => list(args),
                Expr::Method { target, .. } => exact(target),
                _ => {}
            }
        }
        let e = parse_expression(&text).unwrap();
        let Expr::Set(members) = &e else { panic!("a set") };
        assert_eq!(members.len(), 1_004);
        exact(&e);
        // (What is written is what is read.)
        assert!(matches!(&members[1_003], Expr::Method { target, name, args: None }
            if &**name == "Children" && matches!(&**target, Expr::Id(p) if &*p[0].name == "m]n" && p[0].bracketed())));
    }

    /// The names of a query are places in its text: none is a string of
    /// its own but one written with a doubled bracket, and the text is held
    /// by them alone once whoever parsed it lets go of it.
    #[test]
    fn names_are_places_in_the_text() {
        let text: Arc<str> =
            Arc::from("SELECT {[d].[h].[\u{e9}t\u{e9} 1], [d].[h].[a]]b], d.h.plain} ON 0 FROM [db].[c\u{2603}]");
        let q = parse_query_of(&text).unwrap();
        let Expr::Set(members) = &q.axes[0].set else { panic!("a set") };
        let parts = |i: usize| match &members[i] {
            Expr::Id(parts) => parts,
            other => panic!("{other:?}"),
        };
        let names: Vec<Vec<&str>> = (0..3).map(|i| parts(i).iter().map(|p| &*p.name).collect()).collect();
        assert_eq!(names, [["d", "h", "\u{e9}t\u{e9} 1"], ["d", "h", "a]b"], ["d", "h", "plain"]]);
        assert_eq!((q.cube.database.as_deref(), q.cube.cube.as_str()), (Some("db"), "c\u{2603}"));
        // In the text itself, where they were written (the one with a
        // doubled bracket apart, as it is not written so).
        let within = |name: &str| text.as_bytes().as_ptr_range().contains(&name.as_ptr());
        assert!(names[0].iter().chain(&names[2]).all(|n| within(n)));
        assert!(within(names[1][0]) && within(names[1][1]) && !within(names[1][2]));
        // Eight names hold the text beside this test; they keep it.
        assert_eq!(Arc::strong_count(&text), 9);
        let kept = parts(0)[2].name.clone();
        drop(q);
        assert_eq!(Arc::strong_count(&text), 2);
        drop(text);
        assert_eq!(&*kept, "\u{e9}t\u{e9} 1");
        // A name is its letters wherever they stand, and a part its name
        // and whether it was written in brackets.
        let (a, b) = (parse_expression("[x].y").unwrap(), parse_expression("{ [x] . y }").unwrap());
        let (Expr::Id(a), Expr::Set(b)) = (&a, &b) else { panic!("an identifier, a set") };
        let Expr::Id(b) = &b[0] else { panic!("an identifier") };
        assert_eq!(a, b);
        assert!(a[0].bracketed() && !a[1].bracketed());
        assert_ne!(a[0], IdPart::new(Name::new("x"), false));
        assert_eq!(a[0], IdPart::new(Name::new("x"), true));
        let hash = |p: &IdPart| {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            p.hash(&mut h);
            h.finish()
        };
        assert_eq!(hash(&a[0]), hash(&IdPart::new(Name::new("x"), true)));
        assert_eq!(format!("{:?} {}", a[0].name, a[1].name), "\"x\" y");
    }

    #[test]
    fn select_with_axes_slicer_and_with() {
        let q = parse_query(
            "WITH MEMBER [M].[Avg] AS [M].[Sales] / [M].[Units], FORMAT_STRING = '0.0', SOLVE_ORDER = 2 \
             SET [Top] AS {[R].[North], [R].[South]} \
             SELECT NON EMPTY {[Mo].[Jan], [Mo].[Q1].Children} ON COLUMNS, [Top] ON 1 \
             FROM [db].[Sales] WHERE ([M].[Sales])",
        )
        .unwrap();
        assert_eq!(q.with.len(), 2);
        assert!(matches!(&q.with[0], WithItem::Member { solve_order: 2, format_string: Some(f), .. } if f == "0.0"));
        assert_eq!(q.axes.len(), 2);
        assert!(q.axes[0].non_empty);
        assert_eq!(q.cube, CubeRef { database: Some("db".into()), cube: "Sales".into() });
        assert!(q.slicer.is_some());
    }

    #[test]
    fn methods_and_ids() {
        let e = parse_expression("[Mo].[Q1].Children").unwrap();
        assert!(matches!(e, Expr::Method { ref name, args: None, .. } if &**name == "Children"));
        let e = parse_expression("Descendants([R].[Total], 1, SELF_AND_AFTER)").unwrap();
        assert!(matches!(e, Expr::Call { ref args, .. } if args.len() == 3));
        let e = parse_expression("[R].[Total].Lag(1).Name").unwrap();
        assert!(matches!(e, Expr::Method { ref name, .. } if &**name == "Name"));
        let e = parse_expression("[a]]b].x").unwrap();
        assert!(matches!(e, Expr::Id(ref p) if &*p[0].name == "a]b" && p.len() == 2));
        let e = parse_expression("IIF(1 > 0 AND NOT 2 = 3, 'y''es', \"no\")").unwrap();
        assert!(matches!(e, Expr::Call { .. }));
        assert!(parse_expression("CASE WHEN 1 THEN 2 ELSE 3 END").is_ok());
        assert!(parse_expression("{[R].[a]:[R].[b]}").is_ok());
        assert!(parse_expression("{ -- comment\n [R].[a] /* c */ }").is_ok());
    }

    #[test]
    fn errors() {
        assert!(parse_query("SELECT FROM").is_err());
        assert!(parse_query("SELECT {[a]} ON 1 FROM [c]").is_err());
        assert!(parse_expression("{[a]").is_err());
    }
}
