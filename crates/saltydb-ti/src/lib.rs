//! Processes: a scripting language for loading and maintaining data, with
//! four procedures (Prolog; Metadata and Data once per data source record;
//! Epilog), data sources (text files, cube views, dimension subsets),
//! parameters, and transactional execution. See `docs/processes.md`.
//!
//! The interpreter, its data sources, chores' runs and the debugger sit
//! above the engine (`saltydb-core`), which stores processes and chores
//! (`saltydb_core::ti`) and never runs one.

pub mod chore;
pub mod compat;
mod dates;
pub mod debug;
pub mod functions;
mod odbc;
pub mod parse;
pub mod run;
pub mod source;

/// The definitions the engine stores.
pub use saltydb_core::ti::process;

pub use chore::{execute_chore, TaskOutcome};
pub use parse::{CompileError, Procedure};
pub use run::{
    check, execute, execute_definition, DrillReturn, Env, ErrorLog, Hooks, Outcome, Status, COMMAND_ENVIRONMENT,
};
pub use saltydb_core::ti::{
    Chore, ChorePatch, ChoreTask, DataSource, ParamValue, Parameter, Process, ProcessPatch, SourceValue, VarKind,
    Variable,
};
