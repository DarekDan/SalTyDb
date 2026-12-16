use thiserror::Error;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Engine errors. Variants are specific enough for the REST layer to map
/// them onto the reference server's status codes and error codes.
///
/// Every text is a sentence: a capital first and a full stop last (the
/// style of the texts clients read beside them). The kind of failure, where
/// the text names one, comes before a colon; the detail after it is the
/// fragment a caller gave (`Error::invalid("cells of ...")`), lower case,
/// with the full stop added here ([`sentence_end`]); the REST layer makes a
/// detail it sends alone a sentence ([`sentence`]). What a caller does
/// about an error is decided by its variant, never by its text.
#[derive(Debug, Error)]
pub enum Error {
    /// `kind` is the kind of object (`Dimension`, `Element`, ...: the
    /// collection types of the REST API); `name` the object name as requested.
    #[error("{kind} '{name}' does not exist.")]
    NotFound { kind: &'static str, name: String },

    #[error("{kind} '{name}' already exists.")]
    AlreadyExists { kind: &'static str, name: String },

    #[error("'{name}' is not a valid {kind} name.")]
    InvalidName { kind: &'static str, name: String },

    #[error("Invalid operation: {}", sentence_end(.0))]
    Invalid(String),

    /// A value cannot be stored in a cell or attribute of another type.
    #[error("Type mismatch: {}", sentence_end(.0))]
    TypeMismatch(String),

    /// A leaf element would get two different types within a dimension.
    #[error("Conflicting leaf types: {0}.")]
    LeafTypeConflict(String),

    /// One name would be a leaf and a consolidation of a dimension.
    #[error("A leaf and a consolidation cannot have one name: {}", sentence_end(.0))]
    LeafConsolidation(String),

    /// A consolidation in the `Leaves` hierarchy.
    #[error("The Leaves hierarchy holds leaves only.")]
    LeavesConsolidation,

    #[error("Adding '{child}' under '{parent}' would make a cycle.")]
    Cycle { parent: String, child: String },

    #[error("'{child}' is already a child of '{parent}'.")]
    DuplicateEdge { parent: String, child: String },

    #[error("The cell is a consolidation and cannot be written: {0}.")]
    ConsolidatedWrite(String),

    /// The cell is calculated by a rule.
    #[error("A rule calculates this cell: it cannot be written.")]
    RuleApplies(String),
    #[error("'{0}' is a string element: a consolidation's children are numbers.")]
    TextComponent(String),

    /// A string cell cannot be written (e.g. a string rule calculates it).
    #[error("This string cell cannot be written (a rule calculates it).")]
    StringCellUpdate(String),

    /// Not permitted by object security (the error code clients act on, and
    /// the text).
    #[error("{message}")]
    AccessDenied { code: &'static str, message: String },

    /// What is asked needs its user to have given their credentials lately
    /// (`Security.ReauthMinutes`): sent again, the request is let through.
    #[error("sign in again: {0}")]
    SignInAgain(String),

    /// A spreading command cannot update the cell.
    #[error("The spreading reaches a cell that cannot be written.")]
    NotUpdatable(String),
    /// A write conflicts with a consolidation hold (the reference server code 184).
    #[error("{0}")]
    ConsolidationHold(String),
    /// A relative spread's reference does not fit the target (the reference server code 185).
    #[error("The spreading's reference does not fit the cells it is applied to.")]
    SpreadConsolidationRule,

    #[error("The cell names {got} elements; the cube has {expected} dimensions.")]
    WrongArity { expected: usize, got: usize },

    /// A dimension is still used by a cube.
    #[error("{0}: it cannot be deleted.")]
    InUse(String),

    /// A writer waited too long for a transaction holding a cube.
    #[error("Timed out waiting for the lock on cube '{0}'.")]
    LockTimeout(String),

    /// A writer's wait for a lock closed a cycle of transactions waiting
    /// for each other (see `deadlock`): it gave up so the others go on.
    #[error("Deadlock: gave up waiting for {0}, held by a transaction that waits for this one.")]
    Deadlock(String),

    /// The work was cancelled (the cancel action on `Threads('id')`).
    #[error("The work was cancelled.")]
    Cancelled,

    /// A query would need more memory than allowed (code 88).
    #[error("The query needs more memory than it is allowed ({0}).")]
    MemoryLimit(String),

    /// A write would take one user's sandboxes past the changed cells they
    /// may hold together (code 88).
    #[error("The sandboxes cannot take the cells: {}", sentence_end(.0))]
    SandboxFull(String),

    #[error("Configuration error: {}", sentence_end(.0))]
    Config(String),

    /// The write-ahead log could not be written, read or replayed.
    #[error("Write-ahead log: {}", sentence_end(.0))]
    Log(String),

    /// A file of stored data (a checkpoint, a run, a snapshot, an image
    /// sent by another node) is damaged, or could not be made.
    #[error("Stored data: {}", sentence_end(.0))]
    Stored(String),

    /// The cluster cannot serve the request now: no leader, no quorum, a
    /// node that stopped answering. `sent` is whether the request may
    /// have reached the node it was for: one that did not can be sent
    /// again without being applied twice.
    #[error("Cluster: {}{}", if *.sent { "" } else { "not sent: " }, sentence_end(.message))]
    Cluster { sent: bool, message: String },

    /// Another node answered what it was asked with something that cannot
    /// be right, or has not caught up with what this node needs of it.
    #[error("Another node: {}", sentence_end(.0))]
    Remote(String),

    #[error("I/O error: {}", sentence_end(&.0.to_string()))]
    Io(#[from] std::io::Error),
}

impl From<saltydb_store::Error> for Error {
    fn from(e: saltydb_store::Error) -> Self {
        match e {
            saltydb_store::Error::Stored(s) => Error::Stored(s),
            saltydb_store::Error::Io(e) => Error::Io(e),
        }
    }
}

/// A text ending as a sentence ends: with its own `.`, `!` or `?`, or a
/// full stop added.
pub fn sentence_end(text: &str) -> std::borrow::Cow<'_, str> {
    if text.is_empty() || text.ends_with(['.', '!', '?']) {
        std::borrow::Cow::Borrowed(text)
    } else {
        std::borrow::Cow::Owned(format!("{text}."))
    }
}

/// A text as a sentence: its first letter a capital and [`sentence_end`].
pub fn sentence(text: &str) -> String {
    let ended = sentence_end(text);
    let mut chars = ended.chars();
    match chars.next() {
        Some(first) if first.is_lowercase() => first.to_uppercase().chain(chars).collect(),
        _ => ended.into_owned(),
    }
}

impl Error {
    /// The error for a change or an action `Security.ReauthMinutes`
    /// guards, asked for by a session whose user gave their credentials
    /// longer ago.
    pub fn sign_in_again(what: &str) -> Error {
        Error::SignInAgain(format!(
            "{what} needs your credentials given lately (Security.ReauthMinutes): send them with the request"
        ))
    }

    pub fn not_found(kind: &'static str, name: impl Into<String>) -> Self {
        Error::NotFound { kind, name: name.into() }
    }

    pub fn exists(kind: &'static str, name: impl Into<String>) -> Self {
        Error::AlreadyExists { kind, name: name.into() }
    }

    pub fn invalid(msg: impl Into<String>) -> Self {
        Error::Invalid(msg.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every variant's text, with a detail given as callers give it (a
    /// lower-case fragment without a full stop).
    fn every_variant() -> Vec<Error> {
        let d = || "cells of 'x' are read elsewhere".to_string();
        vec![
            Error::not_found("Element", "Jan"),
            Error::exists("Element", "Jan"),
            Error::InvalidName { kind: "Cube", name: "a/b".into() },
            Error::Invalid(d()),
            Error::TypeMismatch(d()),
            Error::LeafTypeConflict(d()),
            Error::LeafConsolidation(d()),
            Error::LeavesConsolidation,
            Error::Cycle { parent: "Q1".into(), child: "Year".into() },
            Error::DuplicateEdge { parent: "Q1".into(), child: "Jan".into() },
            Error::ConsolidatedWrite(d()),
            Error::RuleApplies(d()),
            Error::TextComponent("Note".into()),
            Error::StringCellUpdate(d()),
            Error::AccessDenied { code: "1", message: "Access denied.".into() },
            Error::NotUpdatable(d()),
            Error::ConsolidationHold("The cell is held.".into()),
            Error::SpreadConsolidationRule,
            Error::WrongArity { expected: 2, got: 1 },
            Error::InUse("Dimension 'Region' is used by a cube".into()),
            Error::LockTimeout("Sales".into()),
            Error::Deadlock("cube 'Sales'".into()),
            Error::Cancelled,
            Error::MemoryLimit("2 GB".into()),
            Error::SandboxFull(d()),
            Error::Config(d()),
            Error::Log(d()),
            Error::Stored(d()),
            Error::Cluster { sent: true, message: d() },
            Error::Cluster { sent: false, message: d() },
            Error::Remote(d()),
            Error::Io(std::io::Error::other("disk full")),
        ]
    }

    #[test]
    fn every_text_is_a_sentence() {
        for e in every_variant() {
            let t = e.to_string();
            let first = t.chars().next().unwrap();
            assert!(first.is_uppercase() || first == '\'', "{e:?} does not start as a sentence: {t}");
            assert!(t.ends_with('.') && !t.ends_with(".."), "{e:?} does not end as a sentence: {t}");
        }
    }

    #[test]
    fn the_write_ahead_log_is_not_called_a_transaction_log() {
        assert_eq!(Error::Log("a record cut short".into()).to_string(), "Write-ahead log: a record cut short.");
    }

    #[test]
    fn a_fragment_is_made_a_sentence_once() {
        assert_eq!(sentence("cells of 'x' are read elsewhere"), "Cells of 'x' are read elsewhere.");
        assert_eq!(sentence("Already one."), "Already one.");
        assert_eq!(sentence("why?"), "Why?");
        assert_eq!(sentence("'x' is not known"), "'x' is not known.");
        assert_eq!(sentence(""), "");
        assert_eq!(Error::invalid("done.").to_string(), "Invalid operation: done.");
    }
}
