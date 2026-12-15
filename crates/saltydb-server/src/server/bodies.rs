//! What the bodies of one user's requests hold together (security M7).
//!
//! A request's body is taken in whole, up to `Server.MaxRequestBytes`,
//! before its request waits for its user's turn
//! (`Server.MaxRequestsPerUser`), and a request answered later
//! (`Prefer: respond-async`) keeps its body while it waits without a
//! connection. One user's waiting requests could so hold as many bodies as
//! there are connections or jobs, each as large as a body may be. The
//! bodies of one user in one database with security are held to
//! `Server.UserRequestBodiesMemoryMb` together, counted as they arrive: a
//! body that would pass it is refused.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;

/// A body no larger than this is not counted (nor are its bytes, should it
/// grow past it, left out: from then on the whole body counts). Most
/// requests so cost nothing here; what as many of them as there are
/// connections or jobs hold stays small.
pub(super) const UNCOUNTED: usize = 64 << 10;

/// The bytes each user's bodies hold in each database.
pub(super) struct BodyBudget {
    /// Most bytes one user's bodies hold together (0: no limit).
    most: usize,
    held: Mutex<HashMap<(String, String), usize>>,
}

/// A request's share of its user's budget: given back when dropped.
pub(super) struct BodyHold {
    budget: Arc<BodyBudget>,
    /// `None`: not counted (no limit, or a database without security).
    key: Option<(String, String)>,
    bytes: usize,
}

impl BodyBudget {
    /// `most_mb`: `Server.UserRequestBodiesMemoryMb`. One body of
    /// `largest` bytes (`Server.MaxRequestBytes`) always fits by itself.
    pub(super) fn new(most_mb: usize, largest: usize) -> BodyBudget {
        let most = if most_mb == 0 { 0 } else { (most_mb << 20).max(largest) };
        BodyBudget { most, held: Mutex::new(HashMap::new()) }
    }

    /// A hold for a request of `user` in `database`, of no bytes yet.
    /// `secured`: the database has users (in one without, every request is
    /// the same administrator's and nothing is counted).
    pub(super) fn hold(self: &Arc<Self>, database: &str, user: &str, secured: bool) -> BodyHold {
        let key = (secured && self.most > 0).then(|| (database.to_ascii_lowercase(), user.to_ascii_lowercase()));
        BodyHold { budget: self.clone(), key, bytes: 0 }
    }

    /// What every user's bodies hold together, in bytes (for the tests:
    /// it is back to 0 once no request with a counted body is left).
    #[cfg(feature = "test-support")]
    pub(super) fn held_total(&self) -> usize {
        self.held.lock().values().sum()
    }

    #[cfg(test)]
    pub(super) fn held_by(&self, database: &str, user: &str) -> usize {
        self.held.lock().get(&(database.to_string(), user.to_string())).copied().unwrap_or(0)
    }
}

impl BodyHold {
    /// The body has grown to `total` bytes: whether its user's bodies are
    /// still within their budget with it (it is not counted otherwise).
    pub(super) fn grow_to(&mut self, total: usize) -> bool {
        let Some(key) = &self.key else { return true };
        if total <= UNCOUNTED || total <= self.bytes {
            return true;
        }
        let more = total - self.bytes;
        let mut held = self.budget.held.lock();
        let theirs = held.get(key).copied().unwrap_or(0);
        if theirs.saturating_add(more) > self.budget.most {
            return false;
        }
        held.insert(key.clone(), theirs + more);
        self.bytes = total;
        true
    }
}

impl Drop for BodyHold {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else { return };
        if self.bytes == 0 {
            return;
        }
        let mut held = self.budget.held.lock();
        if let Some(theirs) = held.get_mut(&key) {
            *theirs = theirs.saturating_sub(self.bytes);
            if *theirs == 0 {
                held.remove(&key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One user's bodies are counted together and given back as their
    /// requests end; small bodies, another user's, and those of a database
    /// without security are not held against them.
    #[test]
    fn a_users_bodies_are_counted_together_and_given_back() {
        let mb = 1 << 20;
        let budget = Arc::new(BodyBudget::new(2, mb));
        let mut first = budget.hold("Db", "Bo", true);
        // (As it arrives: each time by what it grew.)
        assert!(first.grow_to(UNCOUNTED) && budget.held_by("db", "bo") == 0);
        assert!(first.grow_to(mb / 2) && first.grow_to(mb));
        assert_eq!(budget.held_by("db", "bo"), mb);
        let mut second = budget.hold("db", "bo", true);
        assert!(second.grow_to(mb));
        let mut third = budget.hold("db", "bo", true);
        assert!(third.grow_to(UNCOUNTED), "a small body costs nothing");
        assert!(!third.grow_to(UNCOUNTED + 1), "past the budget");
        assert_eq!(budget.held_by("db", "bo"), 2 * mb, "a refused body holds nothing");
        // Somebody else, the same name in another database, a database without security: their own.
        assert!(budget.hold("db", "al", true).grow_to(mb));
        assert!(budget.hold("other", "bo", true).grow_to(mb));
        assert!(budget.hold("db", "bo", false).grow_to(64 * mb));
        assert_eq!(budget.held_by("db", "al"), 0, "given back when dropped");
        drop(first);
        assert_eq!(budget.held_by("db", "bo"), mb);
        assert!(third.grow_to(mb));
        drop((second, third));
        assert!(budget.held.lock().is_empty());
        // No limit: nothing is counted. A limit below one body: one body fits.
        let none = Arc::new(BodyBudget::new(0, mb));
        assert!(none.hold("db", "bo", true).grow_to(usize::MAX) && none.held.lock().is_empty());
        let small = Arc::new(BodyBudget::new(1, 4 * mb));
        let mut whole = small.hold("db", "bo", true);
        assert!(whole.grow_to(4 * mb) && !small.hold("db", "bo", true).grow_to(mb));
    }
}
