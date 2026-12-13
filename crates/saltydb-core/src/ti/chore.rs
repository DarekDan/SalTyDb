//! Chores: lists of processes (with parameters) run in order, on demand or
//! on a schedule. (Run by `saltydb_ti::execute_chore`.)

use serde::{Deserialize, Serialize};

use super::process::ParamValue;

/// One step of a chore.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChoreTask {
    pub process: String,
    /// Parameter values passed to the process (by name).
    pub parameters: Vec<(String, ParamValue)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Chore {
    pub name: String,
    /// First scheduled run (ms since the Unix epoch, UTC).
    pub start_ms: i64,
    pub dst_sensitive: bool,
    pub active: bool,
    /// `MultipleCommit` (each task commits on its own) rather than
    /// `SingleCommit`.
    pub multiple_commit: bool,
    /// Seconds between scheduled runs (0: no repetition).
    pub frequency_secs: u64,
    pub tasks: Vec<ChoreTask>,
}

/// The settings of a chore a change gives, and tasks it appends (`None`:
/// kept as they are when the change lands, so settings changed meanwhile
/// by others stay).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChorePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dst_sensitive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multiple_commit: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_secs: Option<u64>,
    /// Appended to the chore's tasks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_tasks: Vec<ChoreTask>,
}

impl ChorePatch {
    /// The given settings put into `c`, the tasks appended.
    pub fn apply(&self, c: &mut Chore) {
        fn put<T: Clone>(to: &mut T, from: &Option<T>) {
            if let Some(v) = from {
                *to = v.clone();
            }
        }
        put(&mut c.start_ms, &self.start_ms);
        put(&mut c.dst_sensitive, &self.dst_sensitive);
        put(&mut c.active, &self.active);
        put(&mut c.multiple_commit, &self.multiple_commit);
        put(&mut c.frequency_secs, &self.frequency_secs);
        c.tasks.extend(self.add_tasks.iter().cloned());
    }
}

impl Chore {
    pub fn new(name: &str, start_ms: i64) -> Chore {
        Chore {
            name: name.to_string(),
            start_ms,
            dst_sensitive: false,
            active: false,
            multiple_commit: false,
            frequency_secs: 0,
            tasks: Vec::new(),
        }
    }

    /// The first scheduled run at or after `after_ms`, if any.
    pub fn next_run(&self, after_ms: i64) -> Option<i64> {
        if self.start_ms >= after_ms {
            return Some(self.start_ms);
        }
        if self.frequency_secs == 0 {
            return None;
        }
        // (In 128 bits: no frequency or start time overflows it.)
        let period = i128::from(self.frequency_secs) * 1000;
        let periods = (i128::from(after_ms) - i128::from(self.start_ms) + period - 1) / period;
        i64::try_from(i128::from(self.start_ms) + periods * period).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule() {
        let mut c = Chore::new("c", 1_000_000);
        c.frequency_secs = 60;
        assert_eq!(c.next_run(0), Some(1_000_000));
        assert_eq!(c.next_run(1_000_000), Some(1_000_000));
        assert_eq!(c.next_run(1_000_001), Some(1_060_000));
        assert_eq!(c.next_run(1_120_000), Some(1_120_000));
        c.frequency_secs = 0;
        assert_eq!(c.next_run(1_000_001), None);
        // Whatever the frequency, no overflow: a run too far off is none.
        c.frequency_secs = u64::MAX;
        assert_eq!(c.next_run(1_000_001), None);
        let c = Chore::new("c", i64::MIN);
        assert_eq!(Chore { frequency_secs: 1, ..c }.next_run(i64::MAX), None);
    }
}
