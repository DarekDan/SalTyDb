//! Processes and chores as the engine stores them: their definitions
//! (code, parameters, variables, data source; a chore's tasks and
//! schedule). The interpreter that runs them is `saltydb-ti`, above the
//! engine. See `docs/processes.md`.

pub mod chore;
pub mod process;

pub use chore::{Chore, ChorePatch, ChoreTask};
pub use process::{DataSource, ParamValue, Parameter, Process, ProcessPatch, SourceValue, VarKind, Variable};
