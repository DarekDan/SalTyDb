use thiserror::Error;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Engine errors. Variants are specific enough for the REST layer to map
/// them onto the reference server's status codes and error codes.
///
/// The texts are of two kinds. Those the reference server words (the
/// sentence-case ones: `NotFound`, `DuplicateEdge`, `RuleApplies`,
/// `StringCellUpdate`, `AccessDenied`, `NotUpdatable`,
/// `SpreadConsolidationRule`, `Cancelled`, `MemoryLimit`) reach clients as
/// they are and must not be reworded. The others are this engine's own:
/// lower case, no full stop, the kind of failure before a colon.
/// What a caller does about an error is decided by its variant, never by
/// its text.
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

    #[error("invalid operation: {0}")]
    Invalid(String),

    /// A value cannot be stored in a cell or attribute of another type.
    #[error("type mismatch: {0}")]
    TypeMismatch(String),

    /// A leaf element would get two different types within a dimension.
    #[error("Conflicting leaf types: {0}.")]
    LeafTypeConflict(String),

    /// One name would be a leaf and a consolidation of a dimension.
    #[error("a leaf and a consolidation cannot have one name: {0}")]
    LeafConsolidation(String),

    /// A consolidation in the `Leaves` hierarchy.
    #[error("the Leaves hierarchy holds leaves only")]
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
    #[error("timed out waiting for the lock on cube '{0}'")]
    LockTimeout(String),

    /// A writer's wait for a lock closed a cycle of transactions waiting
    /// for each other (see `deadlock`): it gave up so the others go on.
    #[error("deadlock: gave up waiting for {0}, held by a transaction that waits for this one")]
    Deadlock(String),

    /// The work was cancelled (`Threads('id')/tm1.CancelOperation`).
    #[error("The work was cancelled.")]
    Cancelled,

    /// A query would need more memory than allowed (code 88).
    #[error("The query needs more memory than it is allowed ({0}).")]
    MemoryLimit(String),

    #[error("configuration error: {0}")]
    Config(String),

    /// The write-ahead log could not be written, read or replayed.
    #[error("transaction log error: {0}")]
    Log(String),

    /// A file of stored data (a checkpoint, a run, a snapshot, an image
    /// sent by another node) is damaged, or could not be made.
    #[error("stored data: {0}")]
    Stored(String),

    /// The cluster cannot serve the request now: no leader, no quorum, a
    /// node that stopped answering. `sent` is whether the request may
    /// have reached the node it was for: one that did not can be sent
    /// again without being applied twice.
    #[error("cluster: {}{message}", if *.sent { "" } else { "not sent: " })]
    Cluster { sent: bool, message: String },

    /// Another node answered what it was asked with something that cannot
    /// be right, or has not caught up with what this node needs of it.
    #[error("another node: {0}")]
    Remote(String),

    #[error("I/O error: {0}")]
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

impl Error {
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
