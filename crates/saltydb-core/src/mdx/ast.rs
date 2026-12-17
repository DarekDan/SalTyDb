//! MDX abstract syntax tree.

use std::sync::Arc;

/// A name a query wrote: a place in the text it was read from, which the
/// names of that text hold together. (A name was a string of its own: a
/// query naming 400,000 members made 1,200,000 of them, most of them the
/// same few dimensions and hierarchies over and over.) A name written with
/// a doubled `]`, and one made apart from a text, holds a text of its own.
#[derive(Clone)]
pub struct Name {
    text: Arc<str>,
    at: u32,
    /// Its length in bytes, and in the top bit whether it was written in
    /// brackets (here, so that a part of an identifier is 24 bytes).
    len: u32,
}

const BRACKETED: u32 = 1 << 31;

impl Name {
    /// A name with a text of its own.
    pub fn new(name: &str) -> Name {
        Name::within(&Arc::from(name), 0, name.len())
    }

    /// The name at a place in a text (in bytes, at character boundaries).
    pub fn within(text: &Arc<str>, at: usize, len: usize) -> Name {
        match (u32::try_from(at), u32::try_from(len)) {
            (Ok(at), Ok(len)) if len < BRACKETED => {
                // (Looked at here once, not at every read.)
                let _ = &text[at as usize..][..len as usize];
                Name { text: text.clone(), at, len }
            }
            // (Past what the places count: a text of its own.)
            _ => Name::new(&text[at..][..len]),
        }
    }

    fn in_brackets(mut self, bracketed: bool) -> Name {
        self.len = (self.len & !BRACKETED) | if bracketed { BRACKETED } else { 0 };
        self
    }
}

impl std::ops::Deref for Name {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        let (at, len) = (self.at as usize, (self.len & !BRACKETED) as usize);
        // (Not looked at again at every read: a name is read for every
        // member of every cell that names it, and the two checked ranges
        // made 20,000 cells of 300 members named 220 ms from 153.)
        // SAFETY: `within`, which alone makes a name, has taken this range
        // of the text (in it, at character boundaries); a text shared is
        // never changed, and the places are changed by nothing.
        unsafe { self.text.get_unchecked(at..at + len) }
    }
}

impl PartialEq for Name {
    #[inline]
    fn eq(&self, other: &Name) -> bool {
        // (The same place in the same text is the same name, its letters
        // not looked at: a member found before is looked up by a copy of
        // the names it was first found by.)
        let (a, b) = (self.len & !BRACKETED, other.len & !BRACKETED);
        a == b && ((self.at == other.at && Arc::ptr_eq(&self.text, &other.text)) || **self == **other)
    }
}

impl Eq for Name {}

impl PartialEq<str> for Name {
    fn eq(&self, other: &str) -> bool {
        &**self == other
    }
}

impl PartialEq<&str> for Name {
    fn eq(&self, other: &&str) -> bool {
        &**self == *other
    }
}

impl std::hash::Hash for Name {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        (**self).hash(h)
    }
}

impl std::fmt::Debug for Name {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&**self, f)
    }
}

impl std::fmt::Display for Name {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self)
    }
}

impl From<&str> for Name {
    fn from(name: &str) -> Name {
        Name::new(name)
    }
}

impl From<String> for Name {
    fn from(name: String) -> Name {
        Name::new(&name)
    }
}

/// One part of a dotted identifier: `[North America]` (bracketed) or `Jan`.
/// (24 bytes: a query that lists members holds three of these a member.)
#[derive(Debug, Clone)]
pub struct IdPart {
    pub name: Name,
}

impl IdPart {
    pub fn new(name: Name, bracketed: bool) -> IdPart {
        IdPart { name: name.in_brackets(bracketed) }
    }

    /// Whether the part was written in brackets.
    pub fn bracketed(&self) -> bool {
        self.name.len & BRACKETED != 0
    }
}

impl PartialEq for IdPart {
    fn eq(&self, other: &IdPart) -> bool {
        self.name == other.name && self.bracketed() == other.bracketed()
    }
}

impl Eq for IdPart {}

impl std::hash::Hash for IdPart {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        self.name.hash(h);
        self.bracketed().hash(h);
    }
}

/// (48 bytes, which a test holds it to: a set of 400,000 members is that
/// many of these. The variants of more are kept small with boxes.)
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Number(f64),
    Str(String),
    Null,
    /// Dotted identifier, e.g. `[Region].[Region].[North]`.
    Id(Vec<IdPart>),
    /// `(a, b, ...)` with two or more items.
    Tuple(Vec<Expr>),
    /// `{a, b, ...}`
    Set(Vec<Expr>),
    /// `Name(args)`
    Call {
        name: super::func::FnName,
        args: Vec<Expr>,
    },
    /// `target.Name` (args `None`) or `target.Name(args)`.
    Method {
        target: Box<Expr>,
        name: Box<str>,
        args: Option<Box<[Expr]>>,
    },
    Unary {
        op: UnOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// `a : b`
    Range(Box<Expr>, Box<Expr>),
    Case {
        operand: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        otherwise: Option<Box<Expr>>,
    },
    /// `x IS NULL`, `x IS EMPTY`, `a IS b`
    Is {
        expr: Box<Expr>,
        what: Box<Expr>,
    },
    /// `[cube].(member, ...)`: a cell value of another (or the same) cube.
    /// Dimensions the tuple leaves out take the current member of the same
    /// dimension in the query context, else their default member (the reference server).
    /// `[database].[cube].(member, ...)` reads a cube of another database
    /// of the server (a SalTyDB extension).
    CubeTuple {
        cube: Box<CubeRef>,
        items: Vec<Expr>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Pow,
    Concat,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Xor,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WithItem {
    Member { path: Vec<IdPart>, expr: Expr, solve_order: i64, format_string: Option<String> },
    Set { name: String, expr: Expr },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Axis {
    pub ordinal: usize,
    pub non_empty: bool,
    /// `compat::IGNORE_BAD_TUPLES`: tuples naming members that do not exist are
    /// left out instead of failing the query.
    pub ignore_bad_tuples: bool,
    pub set: Expr,
    /// `DIMENSION PROPERTIES` (attribute references; `MEMBER_NAME` and
    /// other intrinsic properties are kept too).
    pub properties: Option<Vec<Vec<IdPart>>>,
}

/// `FROM [cube]` or, as a SalTyDB extension, `FROM [database].[cube]`.
#[derive(Debug, Clone, PartialEq)]
pub struct CubeRef {
    pub database: Option<String>,
    pub cube: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub with: Vec<WithItem>,
    pub axes: Vec<Axis>,
    pub cube: CubeRef,
    pub slicer: Option<Expr>,
    pub slicer_properties: Option<Vec<Vec<IdPart>>>,
    /// `CELL PROPERTIES`: the cell properties the query asks for, in upper
    /// case (they become the cellset's default cell properties).
    pub cell_properties: Option<Vec<String>>,
}
