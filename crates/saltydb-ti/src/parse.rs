//! Process language: lexer, parser and type checker.
//!
//! Like the reference server, procedures are statically typed: a variable
//! takes the type of its first assignment (in Prolog, Metadata, Data,
//! Epilog order), using a variable before it is assigned is a compile
//! error, numeric and string expressions cannot be mixed, and logical
//! expressions (comparisons, `&`, `%`, `~`) only appear as `IF` / `WHILE`
//! conditions. String comparisons use the `@` operators.

use std::collections::HashMap;

use super::functions::{self, ArgSpec, Func};
use super::process::{Process, VarKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ty {
    Num,
    Str,
}

impl From<VarKind> for Ty {
    fn from(k: VarKind) -> Ty {
        match k {
            VarKind::Numeric => Ty::Num,
            VarKind::String => Ty::Str,
        }
    }
}

/// The four procedures, in execution order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Procedure {
    Prolog,
    Metadata,
    Data,
    Epilog,
}

impl Procedure {
    pub const ALL: [Procedure; 4] = [Procedure::Prolog, Procedure::Metadata, Procedure::Data, Procedure::Epilog];

    pub fn as_str(self) -> &'static str {
        match self {
            Procedure::Prolog => "Prolog",
            Procedure::Metadata => "Metadata",
            Procedure::Data => "Data",
            Procedure::Epilog => "Epilog",
        }
    }

    pub fn source(self, p: &Process) -> &str {
        match self {
            Procedure::Prolog => &p.prolog,
            Procedure::Metadata => &p.metadata,
            Procedure::Data => &p.data,
            Procedure::Epilog => &p.epilog,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    /// `\`: division that yields 0 when dividing by zero.
    SafeDiv,
    Pow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
}

#[derive(Debug, Clone)]
pub enum Expr {
    Num(f64),
    Str(String),
    Var(usize),
    Neg(Box<Expr>),
    Bin(BinOp, Box<Expr>, Box<Expr>),
    Concat(Box<Expr>, Box<Expr>),
    Call(Func, Vec<Expr>),
    /// `IF(condition, then, else)` as a value.
    If(Box<Cond>, Box<Expr>, Box<Expr>),
}

#[derive(Debug, Clone)]
pub enum Cond {
    Num(CmpOp, Expr, Expr),
    Str(CmpOp, Expr, Expr),
    And(Box<Cond>, Box<Cond>),
    Or(Box<Cond>, Box<Cond>),
    Not(Box<Cond>),
    /// A numeric expression used as a condition (non-zero is true).
    Value(Expr),
}

#[derive(Debug, Clone)]
pub enum Stmt {
    Assign { var: usize, expr: Expr, line: u32 },
    Call { func: Func, args: Vec<Expr>, line: u32 },
    If { arms: Vec<(Cond, Vec<Stmt>)>, otherwise: Vec<Stmt>, line: u32 },
    While { cond: Cond, body: Vec<Stmt>, line: u32 },
    Break { line: u32 },
}

/// How a variable is bound.
#[derive(Debug, Clone, PartialEq)]
pub enum Binding {
    Local,
    Parameter,
    /// A data source variable (index into the process variables).
    Source(usize),
    /// A predefined constant.
    Const(f64),
    /// Shared with the calling and called processes (declared with
    /// `NumericGlobalVariable` / `StringGlobalVariable`).
    Global,
}

#[derive(Debug, Clone)]
pub struct Symbol {
    pub name: String,
    /// Lowercased `name`, precomputed once for `O(1)` global variable lookup.
    pub lower: String,
    pub ty: Ty,
    pub binding: Binding,
}

/// A compile error: the first one of a process is reported.
#[derive(Debug, Clone, PartialEq)]
pub struct CompileError {
    pub procedure: Procedure,
    pub line: u32,
    pub message: String,
}

/// A compiled process.
#[derive(Debug, Clone)]
pub struct Program {
    pub symbols: Vec<Symbol>,
    pub procedures: [Vec<Stmt>; 4],
}

impl Program {
    pub fn procedure(&self, p: Procedure) -> &[Stmt] {
        &self.procedures[p as usize]
    }

    pub fn slot(&self, name: &str) -> Option<usize> {
        self.symbols.iter().position(|s| s.name.eq_ignore_ascii_case(name))
    }
}

/// Implicit string and numeric locals every process has (data source
/// settings that the Prolog may change, error counters).
pub const IMPLICIT: &[(&str, Ty)] = &[
    ("DatasourceType", Ty::Str),
    ("DatasourceNameForServer", Ty::Str),
    ("DatasourceNameForClient", Ty::Str),
    ("DatasourceASCIIDelimiter", Ty::Str),
    ("DatasourceASCIIQuoteCharacter", Ty::Str),
    ("DatasourceASCIIDecimalSeparator", Ty::Str),
    ("DatasourceASCIIThousandSeparator", Ty::Str),
    ("DatasourceASCIIHeaderRecords", Ty::Num),
    ("DatasourceCubeview", Ty::Str),
    ("DatasourceDimensionSubset", Ty::Str),
    ("DatasourceUsername", Ty::Str),
    ("DatasourcePassword", Ty::Str),
    ("DatasourceQuery", Ty::Str),
    ("MinorErrorLogMax", Ty::Num),
    ("OnMinorErrorDoItemSkip", Ty::Num),
    ("PrologMinorErrorCount", Ty::Num),
    ("MetadataMinorErrorCount", Ty::Num),
    ("DataMinorErrorCount", Ty::Num),
    ("EpilogMinorErrorCount", Ty::Num),
    // A view data source's cell value, whichever its kind.
    ("NValue", Ty::Num),
    ("SValue", Ty::Str),
    ("Value_Is_String", Ty::Num),
];

/// Process exit codes (also the values `ExecuteProcess` returns).
pub const EXIT_CODES: &[(&str, f64)] = &[
    ("ProcessExitNormal", 0.0),
    ("ProcessExitWithMessage", 5.0),
    ("ProcessExitMinorError", 7.0),
    ("ProcessExitByBreak", 8.0),
    ("ProcessExitByQuit", 9.0),
    ("ProcessExitSeriousError", 11.0),
    ("ProcessExitOnInit", 12.0),
    ("ProcessExitByChoreQuit", 17.0),
];

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Num(f64),
    Str(String),
    Sym(&'static str),
}

#[derive(Debug, Clone)]
struct Token {
    tok: Tok,
    line: u32,
    /// Byte offsets in the procedure text.
    start: usize,
    end: usize,
}

const SYMBOLS: &[&str] = &[
    "@<>", "@<=", "@>=", "<>", "<=", ">=", "@=", "@<", "@>", "+", "-", "*", "/", "\\", "^", "|", "(", ")", ",", ";",
    "=", "<", ">", "&", "%", "~",
];

fn lex(src: &str) -> Result<Vec<Token>, (u32, usize, String)> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut line = 1u32;
    let mut line_start = true;
    while i < b.len() {
        let c = b[i];
        if c == b'\n' {
            line += 1;
            line_start = true;
            i += 1;
            continue;
        }
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // `#` starts a comment when it is the first thing on a line.
        if c == b'#' && line_start {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        line_start = false;
        let start = i;
        if c == b'\'' {
            let mut s = String::new();
            i += 1;
            loop {
                if i >= b.len() {
                    return Err((line, start, "unterminated string".into()));
                }
                if b[i] == b'\'' {
                    if b.get(i + 1) == Some(&b'\'') {
                        s.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                let ch = src[i..].chars().next().unwrap_or('\0');
                if ch == '\n' {
                    line += 1;
                }
                s.push(ch);
                i += ch.len_utf8();
            }
            out.push(Token { tok: Tok::Str(s), line, start, end: i });
            continue;
        }
        if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
                i += 1;
            }
            if i < b.len()
                && (b[i] == b'e' || b[i] == b'E')
                && (b.get(i + 1).is_some_and(u8::is_ascii_digit)
                    || (matches!(b.get(i + 1), Some(b'+' | b'-')) && b.get(i + 2).is_some_and(u8::is_ascii_digit)))
            {
                i += 2;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let text = &src[start..i];
            let n = text.parse::<f64>().map_err(|_| (line, start, format!("invalid number {text}")))?;
            out.push(Token { tok: Tok::Num(n), line, start, end: i });
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            while i < b.len()
                && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'.' || b[i] == b'$' || b[i] >= 0x80)
            {
                i += 1;
            }
            out.push(Token { tok: Tok::Ident(src[start..i].to_string()), line, start, end: i });
            continue;
        }
        let Some(sym) = SYMBOLS.iter().find(|s| src[i..].starts_with(**s)) else {
            return Err((line, start, format!("unexpected character '{}'", src[i..].chars().next().unwrap_or('?'))));
        };
        i += sym.len();
        out.push(Token { tok: Tok::Sym(sym), line, start, end: i });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

/// Compiles every procedure of a process.
pub fn compile(p: &Process) -> Result<Program, CompileError> {
    let mut symbols: Vec<Symbol> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut define = |symbols: &mut Vec<Symbol>, name: &str, ty: Ty, binding: Binding| {
        let key = name.to_lowercase();
        if let std::collections::hash_map::Entry::Vacant(e) = index.entry(key.clone()) {
            e.insert(symbols.len());
            symbols.push(Symbol { name: name.to_string(), lower: key, ty, binding });
        }
    };
    for (name, value) in EXIT_CODES {
        define(&mut symbols, name, Ty::Num, Binding::Const(*value));
    }
    for (name, ty) in IMPLICIT {
        define(&mut symbols, name, *ty, Binding::Local);
    }
    for prm in &p.parameters {
        define(&mut symbols, &prm.name, prm.kind.into(), Binding::Parameter);
    }
    for (i, v) in p.variables.iter().enumerate() {
        define(&mut symbols, &v.name, v.kind.into(), Binding::Source(i));
    }
    let mut procedures: [Vec<Stmt>; 4] = Default::default();
    for proc in Procedure::ALL {
        let src = proc.source(p);
        let tokens = lex(src).map_err(|(line, at, msg)| CompileError {
            procedure: proc,
            line,
            message: syntax_message(src, at, &msg),
        })?;
        let mut parser = Parser { src, tokens, pos: 0, symbols: &mut symbols, depth: 0, height: 0 };
        procedures[proc as usize] =
            parser.program().map_err(|(line, message)| CompileError { procedure: proc, line, message })?;
    }
    Ok(Program { symbols, procedures })
}

/// `Syntax error on or before: "<up to 20 characters>\n <reason> "`.
fn syntax_message(src: &str, at: usize, reason: &str) -> String {
    let rest = &src[at.min(src.len())..];
    let rest = rest.split(['\r', '\n']).next().unwrap_or("");
    // Up to 20 characters, ending with the statement's semicolon.
    let rest = match rest.find(';') {
        Some(i) => &rest[..=i],
        None => rest,
    };
    let snippet: String = rest.chars().take(20).collect();
    format!("Syntax error on or before: \"\n{snippet}\n {reason} \" ")
}

type PResult<T> = Result<T, (u32, String)>;

/// A parsed operand with its type.
enum Typed {
    Num(Expr),
    Str(Expr),
    Logic(Cond),
}

struct Parser<'a> {
    src: &'a str,
    tokens: Vec<Token>,
    pos: usize,
    symbols: &'a mut Vec<Symbol>,
    /// How deep the expression being read is nested.
    depth: usize,
    /// How many operators deep the expression just read is: the operators
    /// stacked on its deepest operand.
    height: usize,
}

/// The deepest a process's expressions nest (parentheses, arguments,
/// operators): its text must not be able to take the thread's stack.
const MAX_NESTING: usize = 64;

/// The most operators stacked on one operand (`a + b + c + ...` stacks one
/// per `+` on `a`): the tree of such a chain is as deep as it is long, and
/// a process's expression walked, copied and dropped a level at a time must not be able to
/// take the thread's stack.
const MAX_CHAIN: usize = 2000;

/// One open `IF` or `WHILE` block.
enum Open {
    If { arms: Vec<(Cond, Vec<Stmt>)>, cond: Option<Cond>, otherwise: Option<Vec<Stmt>>, line: u32 },
    While { cond: Cond, line: u32 },
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.pos).map(|t| &t.tok)
    }

    fn line(&self) -> u32 {
        self.tokens.get(self.pos).or(self.tokens.last()).map_or(1, |t| t.line)
    }

    /// Error "on or before" the current token: the text from the end of the
    /// previous token.
    fn error<T>(&self, reason: &str) -> PResult<T> {
        let at = match self.pos {
            0 => self.tokens.first().map_or(0, |t| t.start),
            p => self.tokens.get(p - 1).map_or(self.src.len(), |t| t.end),
        };
        Err((self.line(), syntax_message(self.src, at, reason)))
    }

    fn error_at<T>(&self, token: usize, reason: &str) -> PResult<T> {
        let at = match token {
            0 => self.tokens.first().map_or(0, |t| t.start),
            p => self.tokens.get(p - 1).map_or(self.src.len(), |t| t.end),
        };
        let line = self.tokens.get(token).map_or(self.line(), |t| t.line);
        Err((line, syntax_message(self.src, at, reason)))
    }

    fn eat(&mut self, sym: &str) -> bool {
        if matches!(self.peek(), Some(Tok::Sym(s)) if *s == sym) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, sym: &str, reason: &str) -> PResult<()> {
        if self.eat(sym) {
            Ok(())
        } else {
            self.error(reason)
        }
    }

    fn keyword(&self) -> Option<String> {
        match self.peek() {
            Some(Tok::Ident(s)) => Some(s.to_ascii_uppercase()),
            _ => None,
        }
    }

    fn lookup(&self, name: &str) -> Option<usize> {
        self.symbols.iter().position(|s| s.name.eq_ignore_ascii_case(name))
    }

    /// The text of the line a statement starts on (for "undefined" errors).
    fn line_text(&self, line: u32) -> String {
        self.src.split('\n').nth(line as usize - 1).unwrap_or("").trim_end_matches('\r').to_string()
    }

    fn program(&mut self) -> PResult<Vec<Stmt>> {
        let mut stack: Vec<(Open, Vec<Stmt>)> = Vec::new();
        let mut current: Vec<Stmt> = Vec::new();
        while self.pos < self.tokens.len() {
            let (line, first) = (self.line(), self.pos);
            match self.keyword().as_deref() {
                Some("IF") if self.next_is_paren() => {
                    self.pos += 1;
                    let cond = self.condition()?;
                    self.end_statement()?;
                    let outer = std::mem::take(&mut current);
                    stack.push((Open::If { arms: Vec::new(), cond: Some(cond), otherwise: None, line }, outer));
                }
                Some("ELSEIF") => {
                    self.pos += 1;
                    let cond = self.condition()?;
                    self.end_statement()?;
                    match stack.last_mut() {
                        Some((Open::If { arms, cond: c, otherwise: None, .. }, _)) => {
                            let body = std::mem::take(&mut current);
                            arms.push((c.take().expect("open arm"), body));
                            *c = Some(cond);
                        }
                        _ => return self.error_at(first, "ELSEIF without IF"),
                    }
                }
                Some("ELSE") => {
                    self.pos += 1;
                    self.end_statement()?;
                    match stack.last_mut() {
                        Some((Open::If { arms, cond, otherwise: o @ None, .. }, _)) => {
                            let body = std::mem::take(&mut current);
                            arms.push((cond.take().expect("open arm"), body));
                            *o = Some(Vec::new());
                        }
                        _ => return self.error_at(first, "ELSE without IF"),
                    }
                }
                Some("ENDIF") => {
                    self.pos += 1;
                    self.end_statement()?;
                    match stack.pop() {
                        Some((Open::If { mut arms, cond, otherwise, line }, outer)) => {
                            let body = std::mem::take(&mut current);
                            let otherwise = match (cond, otherwise) {
                                (Some(c), None) => {
                                    arms.push((c, body));
                                    Vec::new()
                                }
                                _ => body,
                            };
                            current = outer;
                            current.push(Stmt::If { arms, otherwise, line });
                        }
                        Some(other) => {
                            stack.push(other);
                            return self.error_at(first, "ENDIF without IF");
                        }
                        None => return self.error_at(first, "ENDIF without IF"),
                    }
                }
                Some("WHILE") if self.next_is_paren() => {
                    self.pos += 1;
                    let cond = self.condition()?;
                    self.end_statement()?;
                    let outer = std::mem::take(&mut current);
                    stack.push((Open::While { cond, line }, outer));
                }
                Some("END") if matches!(self.tokens.get(self.pos + 1).map(|t| &t.tok), Some(Tok::Sym(";")) | None) => {
                    self.pos += 1;
                    self.end_statement()?;
                    match stack.pop() {
                        Some((Open::While { cond, line }, outer)) => {
                            let body = std::mem::take(&mut current);
                            current = outer;
                            current.push(Stmt::While { cond, body, line });
                        }
                        Some(other) => {
                            stack.push(other);
                            return self.error_at(first, "END without WHILE");
                        }
                        None => return self.error_at(first, "END without WHILE"),
                    }
                }
                // Out of the innermost loop.
                Some("BREAK")
                    if matches!(self.tokens.get(self.pos + 1).map(|t| &t.tok), Some(Tok::Sym(";")) | None) =>
                {
                    if !stack.iter().any(|(open, _)| matches!(open, Open::While { .. })) {
                        return Err((line, format!("Statement out of place.\n{}", self.line_text(line).trim())));
                    }
                    self.pos += 1;
                    self.end_statement()?;
                    current.push(Stmt::Break { line });
                }
                _ => {
                    if matches!(self.peek(), Some(Tok::Sym(";"))) {
                        return Err((
                            line,
                            "Syntax error on or before: \"\n;\n Empty expression, possible extra \";\" character \" "
                                .into(),
                        ));
                    }
                    let s = self.simple_statement()?;
                    current.extend(s);
                }
            }
        }
        if !stack.is_empty() {
            // (Found out at the last statement.)
            let line = self.tokens.last().map_or(1, |t| t.line);
            return Err((line, format!("END or ENDIF statement missing.\n{}", self.line_text(line).trim())));
        }
        Ok(current)
    }

    fn next_is_paren(&self) -> bool {
        matches!(self.tokens.get(self.pos + 1).map(|t| &t.tok), Some(Tok::Sym("(")))
    }

    fn end_statement(&mut self) -> PResult<()> {
        if self.pos >= self.tokens.len() {
            return Ok(());
        }
        self.expect(";", "missing semicolon")
    }

    /// `(cond)` of IF / ELSEIF / WHILE.
    fn condition(&mut self) -> PResult<Cond> {
        self.expect("(", "missing parenthesis")?;
        let start = self.pos;
        let c = match self.bp(0)? {
            Typed::Logic(c) => c,
            Typed::Num(e) => Cond::Value(e),
            Typed::Str(_) => return self.error_at(start, "logical expression"),
        };
        self.expect(")", "missing parenthesis")?;
        Ok(c)
    }

    /// An assignment or a function call.
    fn simple_statement(&mut self) -> PResult<Option<Stmt>> {
        let line = self.line();
        let Some(Tok::Ident(name)) = self.peek().cloned() else {
            return self.error("invalid statement");
        };
        self.pos += 1;
        if self.eat("=") {
            let start = self.pos;
            let value = self.bp(BP_VALUE)?;
            let (ty, expr) = match value {
                Typed::Num(e) => (Ty::Num, e),
                Typed::Str(e) => (Ty::Str, e),
                Typed::Logic(_) => return self.error_at(start, "invalid numeric expression"),
            };
            self.end_statement()?;
            let var = match self.lookup(&name) {
                Some(i) => {
                    let sym = &self.symbols[i];
                    if matches!(sym.binding, Binding::Const(_)) {
                        return self.error_at(start, "constant cannot be assigned");
                    }
                    if sym.ty != ty {
                        return self.error_at(
                            start,
                            if sym.ty == Ty::Num { "invalid numeric expression" } else { "invalid string expression" },
                        );
                    }
                    i
                }
                None => {
                    let lower = name.to_lowercase();
                    self.symbols.push(Symbol { name: name.clone(), lower, ty, binding: Binding::Local });
                    self.symbols.len() - 1
                }
            };
            return Ok(Some(Stmt::Assign { var, expr, line }));
        }
        let Some(func) = functions::lookup(&name) else {
            return Err((line, format!("Invalid function name \"{name}\".\n{}", self.line_text(line))));
        };
        let args = if self.eat("(") { self.arguments(func)? } else { Vec::new() };
        self.check_arity(func, args.len())?;
        self.end_statement()?;
        // Global variable declarations take effect at compile time.
        if let (Some(ty), [Expr::Str(var)]) = (functions::declares_global(func), args.as_slice()) {
            match self.lookup(var) {
                Some(i) => self.symbols[i].binding = Binding::Global,
                None => {
                    let lower = var.to_lowercase();
                    self.symbols.push(Symbol { name: var.clone(), lower, ty, binding: Binding::Global });
                }
            }
        }
        Ok(Some(Stmt::Call { func, args, line }))
    }

    /// Arguments after `(`, checked against the function's signature.
    fn arguments(&mut self, func: Func) -> PResult<Vec<Expr>> {
        let spec = functions::spec(func);
        let mut args = Vec::new();
        if self.eat(")") {
            return Ok(args);
        }
        loop {
            let start = self.pos;
            let want = spec.args.arg(args.len());
            let value = self.bp(BP_VALUE)?;
            let expr = match (value, want) {
                (Typed::Num(e), Some(Ty::Num) | None) | (Typed::Str(e), Some(Ty::Str) | None) => e,
                (Typed::Num(_), Some(Ty::Str)) => return self.error_at(start, "invalid string expression"),
                (Typed::Str(_), Some(Ty::Num)) => return self.error_at(start, "invalid numeric expression"),
                (Typed::Logic(_), _) => return self.error_at(start, "missing parenthesis"),
            };
            args.push(expr);
            if self.eat(",") {
                continue;
            }
            self.expect(")", "missing parenthesis")?;
            return Ok(args);
        }
    }

    fn check_arity(&self, func: Func, n: usize) -> PResult<()> {
        let spec = functions::spec(func);
        let (min, max) = spec.args.arity();
        if n < min || max.is_some_and(|m| n > m) {
            let line = self.line();
            return Err((line, format!("Wrong number of arguments for function \"{}\".", spec.name)));
        }
        Ok(())
    }

    /// Pratt parser over values and conditions. Binding powers: `%` 1,
    /// `&` 2, `~` 3, comparisons 4, `|` 5, `+ -` 6, `* / \` 7, `^` 8.
    fn bp(&mut self, min: u8) -> PResult<Typed> {
        if self.depth >= MAX_NESTING {
            return self.error("the expression is nested too deeply");
        }
        self.depth += 1;
        let outer = std::mem::take(&mut self.height);
        let e = self.bp_inner(min);
        self.height = self.height.max(outer);
        self.depth -= 1;
        e
    }

    /// The operand of a sign: one level deeper (refused past `MAX_NESTING`).
    fn signed(&mut self) -> PResult<Typed> {
        if self.depth >= MAX_NESTING {
            return self.error("the expression is nested too deeply");
        }
        self.depth += 1;
        let e = self.prefix();
        self.depth -= 1;
        e
    }

    fn bp_inner(&mut self, min: u8) -> PResult<Typed> {
        let left_start = self.pos;
        let mut left = self.prefix()?;
        let mut h = self.height;
        while let Some(Tok::Sym(op)) = self.peek().cloned() {
            let (lbp, rbp) = match op {
                "%" => (1, 2),
                "&" => (2, 3),
                "=" | "<>" | "<" | ">" | "<=" | ">=" | "@=" | "@<>" | "@<" | "@>" | "@<=" | "@>=" => (4, 5),
                "|" => (5, 6),
                "+" | "-" => (6, 7),
                "*" | "/" | "\\" => (7, 8),
                // (To the left, as the others: 2^3^2 is 64.)
                "^" => (9, 10),
                _ => break,
            };
            if lbp < min {
                break;
            }
            let op_pos = self.pos;
            self.pos += 1;
            if matches!(self.peek(), None | Some(Tok::Sym(";" | ")" | ","))) {
                return self.error("invalid operator");
            }
            self.height = 0;
            let right = self.bp(rbp)?;
            h = h.max(self.height) + 1;
            self.height = h;
            if h > MAX_CHAIN {
                return self.error("the expression has too many operators in a row");
            }
            left = self.combine(op, left, right, op_pos, left_start)?;
        }
        Ok(left)
    }

    fn combine(&self, op: &str, left: Typed, right: Typed, op_pos: usize, left_start: usize) -> PResult<Typed> {
        use Typed::*;
        Ok(match (op, left, right) {
            ("%", Logic(a), Logic(b)) => Logic(Cond::Or(Box::new(a), Box::new(b))),
            ("&", Logic(a), Logic(b)) => Logic(Cond::And(Box::new(a), Box::new(b))),
            ("%" | "&", _, _) => return self.error_at(op_pos, "logical expression"),
            ("|", Str(a), Str(b)) => Str(Expr::Concat(Box::new(a), Box::new(b))),
            ("|", _, _) => return self.error_at(op_pos, "invalid string expression"),
            (cmp, Num(a), Num(b)) if !cmp.starts_with('@') && cmp_op(cmp).is_some() => {
                Logic(Cond::Num(cmp_op(cmp).expect("comparison"), a, b))
            }
            (cmp, Str(a), Str(b)) if cmp.starts_with('@') => {
                Logic(Cond::Str(cmp_op(&cmp[1..]).expect("comparison"), a, b))
            }
            (cmp, _, _) if cmp_op(cmp.trim_start_matches('@')).is_some() => {
                return self.error_at(left_start, "logical expression")
            }
            (arith, Num(a), Num(b)) => Num(Expr::Bin(
                match arith {
                    "+" => BinOp::Add,
                    "-" => BinOp::Sub,
                    "*" => BinOp::Mul,
                    "/" => BinOp::Div,
                    "\\" => BinOp::SafeDiv,
                    _ => BinOp::Pow,
                },
                Box::new(a),
                Box::new(b),
            )),
            _ => return self.error_at(op_pos, "invalid numeric expression"),
        })
    }

    fn prefix(&mut self) -> PResult<Typed> {
        let start = self.pos;
        let Some(tok) = self.peek().cloned() else {
            return self.error("invalid expression");
        };
        self.pos += 1;
        Ok(match tok {
            Tok::Num(n) => Typed::Num(Expr::Num(n)),
            Tok::Str(s) => Typed::Str(Expr::Str(s)),
            Tok::Sym("-") => match self.signed()? {
                Typed::Num(e) => Typed::Num(match e {
                    Expr::Num(n) => Expr::Num(-n),
                    e => Expr::Neg(Box::new(e)),
                }),
                _ => return self.error_at(start + 1, "invalid numeric expression"),
            },
            Tok::Sym("+") => self.signed()?,
            Tok::Sym("~") => match self.bp(3)? {
                Typed::Logic(c) => Typed::Logic(Cond::Not(Box::new(c))),
                Typed::Num(e) => Typed::Logic(Cond::Not(Box::new(Cond::Value(e)))),
                Typed::Str(_) => return self.error_at(start + 1, "logical expression"),
            },
            Tok::Sym("(") => {
                let inner = self.bp(0)?;
                self.expect(")", "missing parenthesis")?;
                inner
            }
            Tok::Ident(name) if name.eq_ignore_ascii_case("IF") && matches!(self.peek(), Some(Tok::Sym("("))) => {
                self.pos += 1;
                let cond = match self.bp(0)? {
                    Typed::Logic(c) => c,
                    Typed::Num(e) => Cond::Value(e),
                    Typed::Str(_) => return self.error_at(start + 2, "logical expression"),
                };
                self.expect(",", "missing comma")?;
                let then = self.bp(BP_VALUE)?;
                self.expect(",", "missing comma")?;
                let otherwise = self.bp(BP_VALUE)?;
                self.expect(")", "missing parenthesis")?;
                match (then, otherwise) {
                    (Typed::Num(a), Typed::Num(b)) => Typed::Num(Expr::If(Box::new(cond), Box::new(a), Box::new(b))),
                    (Typed::Str(a), Typed::Str(b)) => Typed::Str(Expr::If(Box::new(cond), Box::new(a), Box::new(b))),
                    _ => return self.error("invalid expression"),
                }
            }
            Tok::Ident(name) => {
                if matches!(self.peek(), Some(Tok::Sym("("))) {
                    // The exit codes are also written as calls:
                    // `ProcessExitNormal()`.
                    let exit_code = EXIT_CODES.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name));
                    if exit_code && matches!(self.tokens.get(self.pos + 1).map(|t| &t.tok), Some(Tok::Sym(")"))) {
                        if let Some(i) = self.lookup(&name) {
                            self.pos += 2;
                            return Ok(Typed::Num(Expr::Var(i)));
                        }
                    }
                    let Some(func) = functions::lookup(&name) else {
                        let line = self.tokens[start].line;
                        return Err((line, format!("Invalid function name \"{name}\".\n{}", self.line_text(line))));
                    };
                    self.pos += 1;
                    let args = self.arguments(func)?;
                    self.check_arity(func, args.len())?;
                    self.call_value(func, args, start)?
                } else if let Some(i) = self.lookup(&name) {
                    let ty = self.symbols[i].ty;
                    match ty {
                        Ty::Num => Typed::Num(Expr::Var(i)),
                        Ty::Str => Typed::Str(Expr::Var(i)),
                    }
                } else if let Some(func) = functions::lookup(&name).filter(|f| functions::spec(*f).args.arity().0 == 0)
                {
                    self.call_value(func, Vec::new(), start)?
                } else {
                    let line = self.tokens[start].line;
                    return Err((
                        line,
                        format!("Variable \"{}\" is undefined.\n{}", name.to_lowercase(), self.line_text(line)),
                    ));
                }
            }
            Tok::Sym(_) => return self.error_at(start, "invalid expression"),
        })
    }

    fn call_value(&self, func: Func, args: Vec<Expr>, start: usize) -> PResult<Typed> {
        match functions::spec(func).ret {
            Some(Ty::Num) => Ok(Typed::Num(Expr::Call(func, args))),
            Some(Ty::Str) => Ok(Typed::Str(Expr::Call(func, args))),
            None => self.error_at(start, "function does not return a value"),
        }
    }
}

/// Values (assignments, arguments) stop before comparisons.
const BP_VALUE: u8 = 5;

fn cmp_op(s: &str) -> Option<CmpOp> {
    Some(match s {
        "=" => CmpOp::Eq,
        "<>" => CmpOp::Ne,
        "<" => CmpOp::Lt,
        ">" => CmpOp::Gt,
        "<=" => CmpOp::Le,
        ">=" => CmpOp::Ge,
        _ => return None,
    })
}

impl ArgSpec {
    /// Expected type of argument `i` (`None`: any).
    pub fn arg(&self, i: usize) -> Option<Ty> {
        match self {
            ArgSpec::Fixed(tys) => tys.get(i).copied(),
            ArgSpec::Optional(tys, _) => tys.get(i).copied(),
            ArgSpec::Variadic(fixed, rest) => fixed.get(i).copied().or(*rest),
            ArgSpec::Pairs(fixed) => match fixed.get(i) {
                Some(t) => Some(*t),
                // (name, value) pairs: names are strings, values any type.
                None if (i - fixed.len()).is_multiple_of(2) => Some(Ty::Str),
                None => None,
            },
        }
    }

    /// (minimum, maximum) number of arguments.
    pub fn arity(&self) -> (usize, Option<usize>) {
        match self {
            ArgSpec::Fixed(tys) => (tys.len(), Some(tys.len())),
            ArgSpec::Optional(tys, min) => (*min, Some(tys.len())),
            ArgSpec::Variadic(fixed, _) => (fixed.len(), None),
            ArgSpec::Pairs(fixed) => (fixed.len(), None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_with(prolog: &str) -> Process {
        let mut p = Process::new("t");
        p.prolog = prolog.into();
        p
    }

    #[test]
    fn statements_and_blocks() {
        let prog = compile(&proc_with(
            "i = 0; acc = '';\n# comment\nWHILE(i < 5);\n i = i + 1;\n IF(i = 2);\n  acc = acc | 'two';\n ELSEIF(i = 4);\n  acc = acc | 'x';\n ELSE;\n  acc = acc | NumberToString(i);\n ENDIF;\nEND;",
        ))
        .unwrap();
        assert_eq!(prog.procedure(Procedure::Prolog).len(), 3);
    }

    #[test]
    fn type_errors_match_the_reference_server() {
        let e = compile(&proc_with("x = 1;\nx = 'a';")).unwrap_err();
        assert_eq!(
            (e.line, e.message.as_str()),
            (2, "Syntax error on or before: \"\n 'a';\n invalid numeric expression \" ")
        );
        let e = compile(&proc_with("x = 1;\ny = x + ;")).unwrap_err();
        assert_eq!(e.line, 2);
        assert!(e.message.contains("\n ;\n"), "{}", e.message);
        let e = compile(&proc_with("IF('a' = 'a'); x=1; ENDIF;")).unwrap_err();
        assert!(e.message.contains("'a' = 'a');\n logical expression"), "{}", e.message);
        let e = compile(&proc_with("ASCIIOutput('f', NumberToString(1 = 1), NumberToString(2));")).unwrap_err();
        assert!(e.message.contains("\n = 1), NumberToStrin\n missing parenthesis"), "{}", e.message);
        let e = compile(&proc_with("ASCIIOutput('f', NumberToString(nope));")).unwrap_err();
        assert_eq!(e.message, "Variable \"nope\" is undefined.\nASCIIOutput('f', NumberToString(nope));");
    }

    #[test]
    fn precedence() {
        // Unary minus binds tighter than ^ (-2^2 = 4).
        let prog = compile(&proc_with("x = -2^2;")).unwrap();
        let Stmt::Assign { expr: Expr::Bin(BinOp::Pow, a, _), .. } = &prog.procedure(Procedure::Prolog)[0] else {
            panic!("{:?}", prog.procedure(Procedure::Prolog))
        };
        assert!(matches!(**a, Expr::Num(n) if n == -2.0));
        // Powers group to the left: 2^3^2 is (2^3)^2.
        let prog = compile(&proc_with("x = 2^3^2;")).unwrap();
        let Stmt::Assign { expr: Expr::Bin(BinOp::Pow, a, b), .. } = &prog.procedure(Procedure::Prolog)[0] else {
            panic!("{:?}", prog.procedure(Procedure::Prolog))
        };
        assert!(matches!(**a, Expr::Bin(BinOp::Pow, ..)) && matches!(**b, Expr::Num(n) if n == 2.0));
    }
}
