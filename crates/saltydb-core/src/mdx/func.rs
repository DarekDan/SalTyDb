//! The MDX functions `Name(arguments)` by name: a call is told which it
//! is once, when the query is parsed, not by its name at every evaluation
//! (a function of a calculated member is called for every cell).

macro_rules! functions {
    ($($variant:ident = $name:literal,)* ; $($wvariant:ident = $wname:path,)*) => {
        /// A function called as `Name(arguments)`.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum Func {
            $($variant,)*
            $($wvariant,)*
        }

        impl Func {
            /// The function of a name in lower case.
            fn of_lower(name: &str) -> Option<Func> {
                Some(match name {
                    $($name => Func::$variant,)*
                    $($wname => Func::$wvariant,)*
                    _ => return None,
                })
            }

            /// Every function.
            pub fn all() -> impl Iterator<Item = Func> {
                [$(Func::$variant,)* $(Func::$wvariant,)*].into_iter()
            }

            /// Its name, in lower case.
            pub fn name(self) -> &'static str {
                match self {
                    $(Func::$variant => $name,)*
                    $(Func::$wvariant => $wname,)*
                }
            }
        }
    };
}

functions! {
    Abs = "abs",
    Addcalculatedmembers = "addcalculatedmembers",
    Aggregate = "aggregate",
    Ancestor = "ancestor",
    Ancestors = "ancestors",
    Ascendants = "ascendants",
    Avg = "avg",
    Bottomcount = "bottomcount",
    Bottompercent = "bottompercent",
    Bottomsum = "bottomsum",
    Cdbl = "cdbl",
    Closingperiod = "closingperiod",
    Coalesceempty = "coalesceempty",
    Correlation = "correlation",
    Count = "count",
    Cousin = "cousin",
    Covariance = "covariance",
    Covariancen = "covariancen",
    Crossjoin = "crossjoin",
    Cstr = "cstr",
    Descendants = "descendants",
    Distinct = "distinct",
    Distinctcount = "distinctcount",
    Drilldownlevel = "drilldownlevel",
    Drilldownlevelbottom = "drilldownlevelbottom",
    Drilldownleveltop = "drilldownleveltop",
    Drilldownmember = "drilldownmember",
    Drilldownmemberbottom = "drilldownmemberbottom",
    Drilldownmembertop = "drilldownmembertop",
    Drilluplevel = "drilluplevel",
    Drillupmember = "drillupmember",
    Escapemdxliteral = "escapemdxliteral",
    Escapemdxstringliteral = "escapemdxstringliteral",
    Except = "except",
    Exists = "exists",
    Extract = "extract",
    Filter = "filter",
    Fix = "fix",
    Format = "format",
    Generate = "generate",
    Head = "head",
    Hierarchize = "hierarchize",
    Iif = "iif",
    Instr = "instr",
    Int = "int",
    Intersect = "intersect",
    Isancestor = "isancestor",
    Isempty = "isempty",
    Isgeneration = "isgeneration",
    Isleaf = "isleaf",
    Issibling = "issibling",
    Lastperiods = "lastperiods",
    Lcase = "lcase",
    Left = "left",
    Len = "len",
    Linkmember = "linkmember",
    Lookupcube = "lookupcube",
    Ltrim = "ltrim",
    Max = "max",
    Median = "median",
    Membertostr = "membertostr",
    Mid = "mid",
    Min = "min",
    Nametoset = "nametoset",
    Nonempty = "nonempty",
    Nonemptycrossjoin = "nonemptycrossjoin",
    Openingperiod = "openingperiod",
    Order = "order",
    Parallelperiod = "parallelperiod",
    Periodstodate = "periodstodate",
    Rank = "rank",
    Right = "right",
    Round = "round",
    Rtrim = "rtrim",
    Settostr = "settostr",
    Sgn = "sgn",
    Sqr = "sqr",
    Stddev = "stddev",
    Stddevp = "stddevp",
    Stdev = "stdev",
    Stdevp = "stdevp",
    Str = "str",
    Stripcalculatedmembers = "stripcalculatedmembers",
    Strtomember = "strtomember",
    Strtoset = "strtoset",
    Strtotuple = "strtotuple",
    Strtovalue = "strtovalue",
    Subset = "subset",
    Sum = "sum",
    Tail = "tail",
    Toggledrillstate = "toggledrillstate",
    Topcount = "topcount",
    Toppercent = "toppercent",
    Topsum = "topsum",
    Trim = "trim",
    Tupletostr = "tupletostr",
    Ucase = "ucase",
    Union = "union",
    Unorder = "unorder",
    Val = "val",
    Var = "var",
    Variance = "variance",
    Variancep = "variancep",
    Varp = "varp",
    ;
    // The reference server's extensions, whose names are in `compat`.
    ExtDrilldownmember = crate::compat::DRILLDOWN_MEMBER,
    ExtFilterbylevel = crate::compat::FILTER_BY_LEVEL,
    ExtFilterbypattern = crate::compat::FILTER_BY_PATTERN,
    ExtMember = crate::compat::MEMBER,
    ExtSort = crate::compat::SORT,
    ExtSortbyindex = crate::compat::SORT_BY_INDEX,
    ExtSubsetall = crate::compat::SUBSET_ALL,
    ExtSubsettoset = crate::compat::SUBSET_TO_SET,
}

impl Func {
    /// The function of a name, in whatever case it is written.
    pub fn named(name: &str) -> Option<Func> {
        Func::of_lower(&name.to_ascii_lowercase())
    }
}

/// The name of a function as a query wrote it, and the function it names
/// (`None`: none that is called so; evaluating it says so).
#[derive(Clone)]
pub struct FnName {
    text: Box<str>,
    func: Option<Func>,
}

impl FnName {
    pub fn new(text: String) -> FnName {
        let func = Func::named(&text);
        FnName { text: text.into_boxed_str(), func }
    }

    pub fn func(&self) -> Option<Func> {
        self.func
    }
}

impl std::ops::Deref for FnName {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

impl PartialEq for FnName {
    fn eq(&self, other: &FnName) -> bool {
        self.text == other.text
    }
}

impl std::fmt::Debug for FnName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.text, f)
    }
}

impl std::fmt::Display for FnName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl From<String> for FnName {
    fn from(text: String) -> FnName {
        FnName::new(text)
    }
}

impl From<&str> for FnName {
    fn from(text: &str) -> FnName {
        FnName::new(text.to_string())
    }
}
