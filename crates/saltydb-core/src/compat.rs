//! Names of a model's language that users write verbatim and that carry the
//! reference server's prefix: the MDX functions and the axis keyword that
//! extend the standard. They are kept unchanged for compatibility, and the
//! engine names them only through this module; everywhere else they go by
//! neutral names (`Func::ExtSubsetall`, ...).

/// The prefix of these names as a literal, for `concat!` (in tests and in
/// query text the engine writes itself).
#[macro_export]
macro_rules! name_prefix {
    () => {
        "TM1"
    };
}

/// The prefix of these names, as error texts and written queries spell it.
pub const NAME_PREFIX: &str = name_prefix!();

// The MDX functions, in lower case (a call's name is matched without case).

/// A member's children (or descendants) put after it in a set.
pub const DRILLDOWN_MEMBER: &str = "tm1drilldownmember";
/// The members of a set at given levels.
pub const FILTER_BY_LEVEL: &str = "tm1filterbylevel";
/// The members of a set whose name (or attribute) matches a pattern.
pub const FILTER_BY_PATTERN: &str = "tm1filterbypattern";
/// The member at an index of a member or a tuple.
pub const MEMBER: &str = "tm1member";
/// A set sorted by member name.
pub const SORT: &str = "tm1sort";
/// A set sorted by index in its hierarchy.
pub const SORT_BY_INDEX: &str = "tm1sortbyindex";
/// Every member of a hierarchy.
pub const SUBSET_ALL: &str = "tm1subsetall";
/// The members of a named subset.
pub const SUBSET_TO_SET: &str = "tm1subsettoset";

/// The keyword before an axis set whose tuples naming members that do not
/// exist are left out (matched without case).
pub const IGNORE_BAD_TUPLES: &str = "TM1IGNORE_BADTUPLES";

#[cfg(test)]
mod tests {
    use crate::mdx::func::Func;

    /// The names are matched in whatever case they are written.
    #[test]
    fn functions_are_named_without_case() {
        for (text, func) in [
            ("TM1SUBSETALL", Func::ExtSubsetall),
            ("tm1subsetall", Func::ExtSubsetall),
            ("Tm1SubsetToSet", Func::ExtSubsettoset),
            ("TM1FilterByLevel", Func::ExtFilterbylevel),
            ("tm1DrillDownMember", Func::ExtDrilldownmember),
            ("TM1SORTBYINDEX", Func::ExtSortbyindex),
            ("tm1sort", Func::ExtSort),
            ("TM1Member", Func::ExtMember),
            ("TM1FILTERBYPATTERN", Func::ExtFilterbypattern),
        ] {
            assert_eq!(Func::named(text), Some(func), "{text}");
        }
        assert_eq!(Func::named("subsetall"), None);
    }
}
