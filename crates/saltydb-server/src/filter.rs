//! OData `$filter` expressions (the subset the reference server supports).
//!
//! * Logical: `and`, `or`, `not`, parentheses
//! * Comparison: `eq`, `ne`, `gt`, `ge`, `lt`, `le` (string comparison is
//!   case-sensitive, as in the reference server)
//! * Literals: `'string'` (`''` escapes a quote), numbers, `true`, `false`, `null`
//! * Property paths: `Name`, `Attributes/Caption`
//! * Lambdas over navigation collections: `Parents/any(p: p/Name eq 'Q1')`, `all`
//! * Functions: `startswith`, `endswith`, `contains`, `substringof`, `tolower`,
//!   `toupper`, `trim`, `length`, `indexof`, `substring`, `concat`

use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Lit(Val),
    /// Property path; the first segment may name a lambda variable.
    Path(Vec<String>),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Cmp(CmpOp, Box<Expr>, Box<Expr>),
    Call(String, Vec<Expr>),
    /// `add`, `sub`, `mul`, `div`, `mod`.
    Arith(ArithOp, Box<Expr>, Box<Expr>),
    Lambda {
        any: bool,
        nav: Vec<String>,
        var: String,
        body: Box<Expr>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CmpOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
}

impl Val {
    pub(crate) fn from_json(v: &Value) -> Val {
        match v {
            Value::Bool(b) => Val::Bool(*b),
            Value::Number(n) => Val::Num(n.as_f64().unwrap_or(0.0)),
            Value::String(s) => Val::Str(s.clone()),
            _ => Val::Null,
        }
    }

    fn truthy(&self) -> bool {
        matches!(self, Val::Bool(true))
    }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Str(String),
    Num(f64),
    LParen,
    RParen,
    Comma,
    Slash,
    Colon,
}

fn tokenize(s: &str) -> Result<Vec<(usize, Tok)>, String> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let start = i;
        match c {
            c if c.is_whitespace() => i += 1,
            '(' => {
                out.push((start, Tok::LParen));
                i += 1
            }
            ')' => {
                out.push((start, Tok::RParen));
                i += 1
            }
            ',' => {
                out.push((start, Tok::Comma));
                i += 1
            }
            '/' => {
                out.push((start, Tok::Slash));
                i += 1
            }
            ':' => {
                out.push((start, Tok::Colon));
                i += 1
            }
            '\'' => {
                let mut v = String::new();
                i += 1;
                loop {
                    match chars.get(i) {
                        None => return Err(format!("unterminated string at position {start}")),
                        Some('\'') if chars.get(i + 1) == Some(&'\'') => {
                            v.push('\'');
                            i += 2;
                        }
                        Some('\'') => {
                            i += 1;
                            break;
                        }
                        Some(ch) => {
                            v.push(*ch);
                            i += 1;
                        }
                    }
                }
                out.push((start, Tok::Str(v)));
            }
            c if c.is_ascii_digit() || (c == '-' && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit())) => {
                i += 1;
                while i < chars.len() && (chars[i].is_ascii_digit() || matches!(chars[i], '.' | 'e' | 'E')) {
                    i += 1;
                }
                let text: String = chars[start..i].iter().collect();
                let n: f64 = text.parse().map_err(|_| format!("invalid number '{text}'"))?;
                out.push((start, Tok::Num(n)));
            }
            c if c.is_alphanumeric() || c == '_' || c == '$' => {
                while i < chars.len() && (chars[i].is_alphanumeric() || matches!(chars[i], '_' | '$' | '.')) {
                    i += 1;
                }
                out.push((start, Tok::Ident(chars[start..i].iter().collect())));
            }
            other => return Err(format!("unexpected character '{other}' at position {start}")),
        }
    }
    Ok(out)
}

struct Parser {
    toks: Vec<(usize, Tok)>,
    pos: usize,
    /// How deep the expression being read is nested.
    depth: usize,
    /// How many operators deep the expression just read is: the operators
    /// stacked on its deepest operand.
    height: usize,
}

/// The deepest a filter's expressions nest (parentheses, `not`): a request
/// must not be able to take the thread's stack (which ends the server).
const MAX_NESTING: usize = 64;

/// The most operators stacked on one operand (`a + b + c + ...` stacks one
/// per `+` on `a`): the tree of such a chain is as deep as it is long, and
/// a filter walked, copied and dropped a level at a time must not be able to
/// take the thread's stack.
const MAX_CHAIN: usize = 2000;

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos).map(|(_, t)| t)
    }

    fn peek_word(&self, w: &str) -> bool {
        matches!(self.peek(), Some(Tok::Ident(s)) if s.eq_ignore_ascii_case(w))
    }

    fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).map(|(_, t)| t.clone());
        self.pos += 1;
        t
    }

    fn err(&self, what: &str) -> String {
        let at = self.toks.get(self.pos).map(|(p, _)| *p).unwrap_or(usize::MAX);
        if at == usize::MAX {
            format!("Syntax error at end of $filter: {what}")
        } else {
            format!("Syntax error at position {at} in $filter: {what}")
        }
    }

    fn expect(&mut self, t: Tok, what: &str) -> Result<(), String> {
        if self.peek() == Some(&t) {
            self.pos += 1;
            Ok(())
        } else {
            Err(self.err(what))
        }
    }

    fn or(&mut self) -> Result<Expr, String> {
        self.nested(Self::or_inner)
    }

    /// Reads one level deeper (refused past `MAX_NESTING`).
    fn nested(&mut self, f: impl FnOnce(&mut Self) -> Result<Expr, String>) -> Result<Expr, String> {
        if self.depth >= MAX_NESTING {
            return Err(self.err("the expression is nested too deeply"));
        }
        self.depth += 1;
        let outer = std::mem::take(&mut self.height);
        let e = f(self);
        self.height = self.height.max(outer);
        self.depth -= 1;
        e
    }

    /// Reads the right operand of an operator whose left one is `h`
    /// operators deep, and counts the operator (refused past `MAX_CHAIN`).
    fn right(&mut self, h: &mut usize, f: impl FnOnce(&mut Self) -> Result<Expr, String>) -> Result<Expr, String> {
        self.height = 0;
        let e = f(self)?;
        *h = (*h).max(self.height) + 1;
        self.height = *h;
        if *h > MAX_CHAIN {
            return Err(self.err("the expression has too many operators in a row"));
        }
        Ok(e)
    }

    fn or_inner(&mut self) -> Result<Expr, String> {
        let mut l = self.and()?;
        let mut h = self.height;
        while self.peek_word("or") {
            self.pos += 1;
            l = Expr::Or(Box::new(l), Box::new(self.right(&mut h, Self::and)?));
        }
        Ok(l)
    }

    fn and(&mut self) -> Result<Expr, String> {
        let mut l = self.unary()?;
        let mut h = self.height;
        while self.peek_word("and") {
            self.pos += 1;
            l = Expr::And(Box::new(l), Box::new(self.right(&mut h, Self::unary)?));
        }
        Ok(l)
    }

    fn unary(&mut self) -> Result<Expr, String> {
        if self.peek_word("not") {
            self.pos += 1;
            return Ok(Expr::Not(Box::new(self.nested(Self::unary)?)));
        }
        self.cmp()
    }

    /// Sums and differences of `term`s.
    fn sum(&mut self) -> Result<Expr, String> {
        let mut l = self.term()?;
        let mut h = self.height;
        loop {
            let op = match self.peek() {
                Some(Tok::Ident(w)) if w.eq_ignore_ascii_case("add") => ArithOp::Add,
                Some(Tok::Ident(w)) if w.eq_ignore_ascii_case("sub") => ArithOp::Sub,
                _ => return Ok(l),
            };
            self.pos += 1;
            l = Expr::Arith(op, Box::new(l), Box::new(self.right(&mut h, Self::term)?));
        }
    }

    /// Products and quotients.
    fn term(&mut self) -> Result<Expr, String> {
        let mut l = self.primary()?;
        let mut h = self.height;
        loop {
            let op = match self.peek() {
                Some(Tok::Ident(w)) if w.eq_ignore_ascii_case("mul") => ArithOp::Mul,
                Some(Tok::Ident(w)) if w.eq_ignore_ascii_case("div") => ArithOp::Div,
                Some(Tok::Ident(w)) if w.eq_ignore_ascii_case("mod") => ArithOp::Mod,
                _ => return Ok(l),
            };
            self.pos += 1;
            l = Expr::Arith(op, Box::new(l), Box::new(self.right(&mut h, Self::primary)?));
        }
    }

    fn cmp(&mut self) -> Result<Expr, String> {
        let l = self.sum()?;
        let op = match self.peek() {
            Some(Tok::Ident(w)) => match w.to_ascii_lowercase().as_str() {
                "eq" => Some(CmpOp::Eq),
                "ne" => Some(CmpOp::Ne),
                "gt" => Some(CmpOp::Gt),
                "ge" => Some(CmpOp::Ge),
                "lt" => Some(CmpOp::Lt),
                "le" => Some(CmpOp::Le),
                _ => None,
            },
            _ => None,
        };
        match op {
            Some(op) => {
                self.pos += 1;
                Ok(Expr::Cmp(op, Box::new(l), Box::new(self.sum()?)))
            }
            None => Ok(l),
        }
    }

    fn primary(&mut self) -> Result<Expr, String> {
        match self.next() {
            Some(Tok::LParen) => {
                let e = self.or()?;
                self.expect(Tok::RParen, "expecting ')'")?;
                Ok(e)
            }
            Some(Tok::Str(s)) => Ok(Expr::Lit(Val::Str(s))),
            Some(Tok::Num(n)) => Ok(Expr::Lit(Val::Num(n))),
            Some(Tok::Ident(w)) => {
                match w.to_ascii_lowercase().as_str() {
                    "true" => return Ok(Expr::Lit(Val::Bool(true))),
                    "false" => return Ok(Expr::Lit(Val::Bool(false))),
                    "null" => return Ok(Expr::Lit(Val::Null)),
                    _ => {}
                }
                if self.peek() == Some(&Tok::LParen) {
                    self.pos += 1;
                    let mut args = Vec::new();
                    if self.peek() != Some(&Tok::RParen) {
                        loop {
                            args.push(self.or()?);
                            if self.peek() == Some(&Tok::Comma) {
                                self.pos += 1;
                            } else {
                                break;
                            }
                        }
                    }
                    self.expect(Tok::RParen, "expecting ')'")?;
                    return Ok(Expr::Call(w.to_ascii_lowercase(), args));
                }
                let mut path = vec![w];
                while self.peek() == Some(&Tok::Slash) {
                    self.pos += 1;
                    let Some(Tok::Ident(seg)) = self.next() else {
                        return Err(self.err("expecting a property name"));
                    };
                    let lower = seg.to_ascii_lowercase();
                    if (lower == "any" || lower == "all") && self.peek() == Some(&Tok::LParen) {
                        self.pos += 1;
                        // (`any()`: whether there is one.)
                        if lower == "any" && self.peek() == Some(&Tok::RParen) {
                            self.pos += 1;
                            let body = Box::new(Expr::Lit(Val::Bool(true)));
                            return Ok(Expr::Lambda { any: true, nav: path, var: String::new(), body });
                        }
                        let Some(Tok::Ident(var)) = self.next() else {
                            return Err(self.err("expecting a lambda variable"));
                        };
                        self.expect(Tok::Colon, "expecting ':'")?;
                        let body = self.or()?;
                        self.expect(Tok::RParen, "expecting ')'")?;
                        return Ok(Expr::Lambda { any: lower == "any", nav: path, var, body: Box::new(body) });
                    }
                    path.push(seg);
                }
                Ok(Expr::Path(path))
            }
            _ => Err(self.err("expecting an expression")),
        }
    }
}

pub fn parse(s: &str) -> Result<Expr, String> {
    let mut p = Parser { toks: tokenize(s)?, pos: 0, depth: 0, height: 0 };
    let e = p.or()?;
    if p.pos < p.toks.len() {
        return Err(p.err("Expecting end of input."));
    }
    Ok(e)
}

// ---------------------------------------------------------------------------
// Evaluation
// ---------------------------------------------------------------------------

/// Something a filter can be evaluated against.
pub trait Target: Sized {
    /// Value of a property path (`["Attributes","Caption"]`); `None` if the
    /// property does not exist on this type.
    fn property(&self, path: &[String]) -> Option<Value>;
    /// Direct filter value of a property path, avoiding an intermediate JSON
    /// [`Value`] when implemented.
    fn property_val(&self, path: &[String]) -> Option<Val> {
        self.property(path).map(|v| Val::from_json(&v))
    }
    /// Items of a collection navigation property; `None` if unknown.
    fn navigate(&self, name: &str) -> Option<Vec<Self>>;
}

pub struct InvalidRequest;

struct Env<'a, T> {
    it: &'a T,
    vars: Vec<(String, &'a T)>,
}

pub fn evaluate<T: Target>(e: &Expr, it: &T) -> Result<bool, InvalidRequest> {
    let env = Env { it, vars: Vec::new() };
    match eval(e, &env)? {
        // (A number or text is no condition.)
        Val::Num(_) | Val::Str(_) => Err(InvalidRequest),
        v => Ok(v.truthy()),
    }
}

/// Evaluates an expression to a value (used by `$orderby`).
pub fn evaluate_value<T: Target>(e: &Expr, it: &T) -> Result<Val, InvalidRequest> {
    let env = Env { it, vars: Vec::new() };
    eval(e, &env)
}

/// Total order for `$orderby`: nulls first, then booleans, numbers and
/// strings (ordinal, case-sensitive).
pub fn order(a: &Val, b: &Val) -> std::cmp::Ordering {
    fn rank(v: &Val) -> u8 {
        match v {
            Val::Null => 0,
            Val::Bool(_) => 1,
            Val::Num(_) => 2,
            Val::Str(_) => 3,
        }
    }
    match (a, b) {
        (Val::Bool(x), Val::Bool(y)) => x.cmp(y),
        (Val::Num(x), Val::Num(y)) => x.total_cmp(y),
        (Val::Str(x), Val::Str(y)) => x.cmp(y),
        _ => rank(a).cmp(&rank(b)),
    }
}

fn eval<T: Target>(e: &Expr, env: &Env<'_, T>) -> Result<Val, InvalidRequest> {
    // Operators in a row are as deep as the row is long.
    if matches!(e, Expr::And(..) | Expr::Or(..) | Expr::Arith(..)) {
        return saltydb_core::with_stack(|| eval_node(e, env));
    }
    eval_node(e, env)
}

fn eval_node<T: Target>(e: &Expr, env: &Env<'_, T>) -> Result<Val, InvalidRequest> {
    Ok(match e {
        Expr::Lit(v) => v.clone(),
        Expr::Path(path) => {
            let (target, rest) = match env.vars.iter().rev().find(|(n, _)| *n == path[0]) {
                Some((_, t)) => (*t, &path[1..]),
                None => (env.it, &path[..]),
            };
            if rest.is_empty() {
                return Err(InvalidRequest);
            }
            // The number of a collection's items.
            if let [nav, count] = rest {
                if count == "$count" {
                    return Ok(Val::Num(target.navigate(nav).ok_or(InvalidRequest)?.len() as f64));
                }
            }
            target.property_val(rest).ok_or(InvalidRequest)?
        }
        Expr::Not(x) => Val::Bool(!eval(x, env)?.truthy()),
        Expr::And(a, b) => Val::Bool(eval(a, env)?.truthy() && eval(b, env)?.truthy()),
        Expr::Or(a, b) => Val::Bool(eval(a, env)?.truthy() || eval(b, env)?.truthy()),
        Expr::Cmp(op, a, b) => Val::Bool(compare(*op, &eval(a, env)?, &eval(b, env)?)),
        Expr::Arith(op, a, b) => {
            let (Val::Num(x), Val::Num(y)) = (eval(a, env)?, eval(b, env)?) else { return Err(InvalidRequest) };
            let whole = x.fract() == 0.0 && y.fract() == 0.0;
            match op {
                ArithOp::Add => Val::Num(x + y),
                ArithOp::Sub => Val::Num(x - y),
                ArithOp::Mul => Val::Num(x * y),
                _ if y == 0.0 => return Err(InvalidRequest),
                // (Of whole numbers, the whole part.)
                ArithOp::Div => Val::Num(if whole { (x / y).trunc() } else { x / y }),
                ArithOp::Mod => Val::Num(x % y),
            }
        }
        Expr::Lambda { any, nav, var, body } => {
            let (target, rest) = match env.vars.iter().rev().find(|(n, _)| *n == nav[0]) {
                Some((_, t)) => (*t, &nav[1..]),
                None => (env.it, &nav[..]),
            };
            if rest.len() != 1 {
                return Err(InvalidRequest);
            }
            let items = target.navigate(&rest[0]).ok_or(InvalidRequest)?;
            let mut result = !*any;
            for item in &items {
                let mut vars: Vec<(String, &T)> = env.vars.clone();
                vars.push((var.clone(), item));
                let inner = Env { it: env.it, vars };
                let hit = eval(body, &inner)?.truthy();
                if *any && hit {
                    result = true;
                    break;
                }
                if !*any && !hit {
                    result = false;
                    break;
                }
            }
            Val::Bool(result)
        }
        Expr::Call(name, args) => {
            let vals: Vec<Val> = args.iter().map(|a| eval(a, env)).collect::<Result<_, _>>()?;
            call(name, &vals)?
        }
    })
}

fn compare(op: CmpOp, a: &Val, b: &Val) -> bool {
    use std::cmp::Ordering;
    let ord = match (a, b) {
        (Val::Num(x), Val::Num(y)) => x.partial_cmp(y),
        (Val::Str(x), Val::Str(y)) => Some(x.cmp(y)),
        (Val::Bool(x), Val::Bool(y)) => Some(x.cmp(y)),
        (Val::Null, Val::Null) => Some(Ordering::Equal),
        _ => None,
    };
    match (op, ord) {
        (CmpOp::Eq, o) => o == Some(Ordering::Equal),
        (CmpOp::Ne, o) => o != Some(Ordering::Equal),
        (_, None) => false,
        (CmpOp::Gt, Some(o)) => o == Ordering::Greater,
        (CmpOp::Ge, Some(o)) => o != Ordering::Less,
        (CmpOp::Lt, Some(o)) => o == Ordering::Less,
        (CmpOp::Le, Some(o)) => o != Ordering::Greater,
    }
}

fn s(v: &Val) -> Option<&str> {
    match v {
        Val::Str(s) => Some(s),
        _ => None,
    }
}

fn call(name: &str, a: &[Val]) -> Result<Val, InvalidRequest> {
    let arity = |n: usize| {
        if a.len() == n {
            Ok(())
        } else {
            Err(InvalidRequest)
        }
    };
    Ok(match name {
        "startswith" | "endswith" | "contains" => {
            arity(2)?;
            match (s(&a[0]), s(&a[1])) {
                (Some(x), Some(y)) => Val::Bool(match name {
                    "startswith" => x.starts_with(y),
                    "endswith" => x.ends_with(y),
                    _ => x.contains(y),
                }),
                _ => Val::Bool(false),
            }
        }
        "substringof" => {
            arity(2)?;
            match (s(&a[0]), s(&a[1])) {
                (Some(sub), Some(x)) => Val::Bool(x.contains(sub)),
                _ => Val::Bool(false),
            }
        }
        "tolower" | "toupper" | "trim" => {
            arity(1)?;
            match s(&a[0]) {
                Some(x) => Val::Str(match name {
                    "tolower" => x.to_lowercase(),
                    "toupper" => x.to_uppercase(),
                    _ => x.trim().to_string(),
                }),
                None => Val::Null,
            }
        }
        "length" => {
            arity(1)?;
            s(&a[0]).map(|x| Val::Num(x.chars().count() as f64)).unwrap_or(Val::Null)
        }
        "indexof" => {
            arity(2)?;
            match (s(&a[0]), s(&a[1])) {
                (Some(x), Some(y)) => Val::Num(match x.find(y) {
                    Some(byte) => x[..byte].chars().count() as f64,
                    None => -1.0,
                }),
                _ => Val::Null,
            }
        }
        "substring" => {
            if a.len() != 2 && a.len() != 3 {
                return Err(InvalidRequest);
            }
            let Some(x) = s(&a[0]) else {
                return Ok(Val::Null);
            };
            let Val::Num(start) = a[1] else {
                return Err(InvalidRequest);
            };
            let chars: Vec<char> = x.chars().collect();
            let start = (start.max(0.0) as usize).min(chars.len());
            let end = match a.get(2) {
                Some(Val::Num(n)) => start.saturating_add(n.max(0.0) as usize).min(chars.len()),
                Some(_) => return Err(InvalidRequest),
                None => chars.len(),
            };
            Val::Str(chars[start..end].iter().collect())
        }
        "concat" => {
            arity(2)?;
            match (s(&a[0]), s(&a[1])) {
                (Some(x), Some(y)) => Val::Str(format!("{x}{y}")),
                _ => Val::Null,
            }
        }
        _ => return Err(InvalidRequest),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Filters changed at random (`saltydb_core::garbled_text`, the same on
    /// every run) are parsed or refused: none stops the parser, however
    /// deep what a change nests.
    #[test]
    fn filters_changed_at_random_are_parsed_or_refused() {
        let corpus = [
            "Name eq 'Q1' and (Level gt 0 or not startswith(Name, 'x'))",
            "Parents/any(p: p/Name eq 'Total' and p/Level ge 1) or Components/$count gt 1",
            "contains(tolower(Attributes/Caption), 'north') and length(trim(Name)) le 12",
            "Type eq 3 and indexof(Name, 'a') ne -1 and (Index add 1) mul 2 div 3 mod 5 lt 4.5e2",
            "substring(Name, 1, 2) eq concat('a', 'b') or endswith(toupper(Name), 'Z') or substringof('q', Name)",
        ];
        for text in corpus {
            parse(text).unwrap_or_else(|e| panic!("{text}: {e}"));
        }
        let mut seed = 0x51A7_5EED_0000_0005u64;
        for n in 0..30_000 {
            let mut text = saltydb_core::garbled_text(&mut seed, corpus[n % corpus.len()]);
            if n % 5 == 0 {
                text = saltydb_core::garbled_text(&mut seed, &text);
            }
            let _ = parse(&text);
        }
    }

    struct T(Value, Vec<T>);

    impl Target for T {
        fn property(&self, path: &[String]) -> Option<Value> {
            let mut v = &self.0;
            for p in path {
                v = v.get(p)?;
            }
            Some(v.clone())
        }
        fn navigate(&self, name: &str) -> Option<Vec<T>> {
            (name == "Parents").then(|| self.1.iter().map(|t| T(t.0.clone(), vec![])).collect())
        }
    }

    fn ev(f: &str, t: &T) -> bool {
        evaluate(&parse(f).unwrap(), t).ok().unwrap()
    }

    /// Operators in a row read into a tree as deep as the row is long: past
    /// a length they are refused (a `$batch` request's address is as long
    /// as its sender likes).
    #[test]
    fn long_chains_are_refused() {
        let t = T(json!({"Name": "January"}), vec![]);
        let chain =
            |word: &str, n: usize| format!("Name eq 'January'{}", format!(" {word} Name eq 'January'").repeat(n));
        let run = |f: String| {
            std::thread::Builder::new()
                .stack_size(2 << 20)
                .spawn(move || parse(&f).map(|_| ()))
                .unwrap()
                .join()
                .unwrap()
        };
        assert!(ev(&chain("or", 1999), &t));
        assert!(ev(&chain("and", 1999), &t));
        for word in ["or", "and"] {
            assert!(run(chain(word, 200_000)).is_err_and(|m| m.contains("too many operators")));
        }
    }

    /// A number or text is no condition, as on the reference server.
    #[test]
    fn a_filter_is_a_condition() {
        let t = T(json!({"Name": "January", "Level": 1}), vec![]);
        for f in ["(Level)", "Name", "Level add 1"] {
            assert!(evaluate(&parse(f).unwrap(), &t).is_err(), "{f}");
        }
        assert!(ev("Level eq 1", &t));
    }

    /// Any numbers a request gives a string function: no failure.
    #[test]
    fn substrings_of_any_bounds() {
        let t = T(json!({"Name": "January"}), vec![]);
        assert!(ev("substring(Name,1,1e300) eq 'anuary'", &t));
        assert!(ev("substring(Name,1e300) eq ''", &t));
        assert!(ev("substring(Name,-5,3) eq 'Jan'", &t));
        assert!(ev("substring(Name,3,-1) eq ''", &t));
    }

    #[test]
    fn expressions() {
        let t = T(
            json!({"Name": "Jan", "Level": 0, "Type": "Numeric", "Attributes": {"Days": 31}}),
            vec![T(json!({"Name":"Q1"}), vec![])],
        );
        assert!(ev("Name eq 'Jan'", &t));
        assert!(!ev("Name eq 'jan'", &t));
        assert!(ev("tolower(Name) eq 'jan'", &t));
        assert!(ev("startswith(Name,'J') and not (Level gt 0)", &t));
        assert!(ev("Attributes/Days ge 31 or Name eq 'x'", &t));
        assert!(ev("Parents/any(p: p/Name eq 'Q1')", &t));
        assert!(!ev("Parents/all(p: p/Name eq 'Q2')", &t));
        assert!(ev("length(Name) eq 3 and indexof(Name,'a') eq 1", &t));
        assert!(!ev("Name eq null", &t));
        assert!(ev("Type ne 'Consolidated'", &t));
        assert!(evaluate(&parse("Bogus eq 1").unwrap(), &t).is_err());
        assert!(parse("Name in ('a','b')").is_err());
        assert!(parse("Name eq 'it''s'").is_ok());
    }
}
