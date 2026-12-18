//! Names of the process language that users and migrated process
//! definitions write verbatim and that carry the reference server's prefix.
//! They are kept unchanged for compatibility, and the interpreter names them
//! only through this module.

/// The function that gives the user a process runs for.
pub const CLIENT_USER: &str = "TM1User";

/// The data-source kind of a cube view, as migrated definitions carry it
/// (matched in upper case; `VIEW` is the same).
pub const CUBE_VIEW_SOURCE: &str = "TM1CUBEVIEW";

/// The data-source kind of a dimension subset, as migrated definitions carry
/// it (matched in upper case; `SUBSET` is the same).
pub const SUBSET_SOURCE: &str = "TM1DIMENSIONSUBSET";
