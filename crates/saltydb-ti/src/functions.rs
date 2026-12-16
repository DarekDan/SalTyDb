//! Signatures of the process functions. Implementations live in `run.rs`
//! (pure string and numeric functions are shared with rules, see
//! [`saltydb_core::scalar`]).

use std::collections::HashMap;
use std::sync::OnceLock;

use super::parse::Ty;

/// A function, as an index into the signature table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Func(pub u16);

#[derive(Debug, Clone, Copy)]
pub enum ArgSpec {
    Fixed(&'static [Ty]),
    /// The listed arguments, the first `min` of them required.
    Optional(&'static [Ty], usize),
    /// Fixed arguments, then any number of arguments of one type
    /// (`None`: any type).
    Variadic(&'static [Ty], Option<Ty>),
    /// Fixed arguments, then (string name, value of any type) pairs.
    Pairs(&'static [Ty]),
}

#[derive(Debug, Clone, Copy)]
pub struct Spec {
    pub name: &'static str,
    pub args: ArgSpec,
    /// `None`: used as a statement only.
    pub ret: Option<Ty>,
    pub op: Builtin,
}

macro_rules! builtins {
    ($( $op:ident $name:tt $args:expr => $ret:expr; )*) => {
        /// What a function does.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Builtin { Pure, $( $op, )* }

        static NAMED: &[Spec] = &[ $( Spec { name: $name, args: $args, ret: $ret, op: Builtin::$op }, )* ];
    };
}

use ArgSpec::{Fixed, Optional, Pairs, Variadic};
const N: Ty = Ty::Num;
const S: Ty = Ty::Str;
const NUM: Option<Ty> = Some(Ty::Num);
const STR: Option<Ty> = Some(Ty::Str);
const VOID: Option<Ty> = None;

builtins! {
    // Flow
    ProcessQuit "ProcessQuit" Fixed(&[]) => VOID;
    ProcessBreak "ProcessBreak" Fixed(&[]) => VOID;
    ProcessError "ProcessError" Fixed(&[]) => VOID;
    ProcessRollback "ProcessRollback" Fixed(&[]) => VOID;
    ItemReject "ItemReject" Fixed(&[S]) => VOID;
    ItemSkip "ItemSkip" Fixed(&[]) => VOID;
    ExecuteProcess "ExecuteProcess" Pairs(&[S]) => NUM;
    RunProcess "RunProcess" Pairs(&[S]) => NUM;
    ChoreQuit "ChoreQuit" Fixed(&[]) => VOID;
    ProcessExists "ProcessExists" Fixed(&[S]) => NUM;
    // Settings that change nothing here (no bulk mode, locks or batches to
    // switch: every write is committed with its transaction).
    EnableBulkLoadMode "EnableBulkLoadMode" Fixed(&[]) => VOID;
    DisableBulkLoadMode "DisableBulkLoadMode" Fixed(&[]) => VOID;
    BatchUpdateStart "BatchUpdateStart" Fixed(&[]) => VOID;
    BatchUpdateFinish "BatchUpdateFinish" Optional(&[N], 0) => VOID;
    LockOn "LockOn" Fixed(&[]) => VOID;
    LockOff "LockOff" Fixed(&[]) => VOID;
    AllowExternalRequests "AllowExternalRequests" Optional(&[N], 0) => VOID;
    NumericSessionVariable "NumericSessionVariable" Fixed(&[S]) => VOID;
    StringSessionVariable "StringSessionVariable" Fixed(&[S]) => VOID;
    ExecuteCommand "ExecuteCommand" Fixed(&[S, N]) => VOID;
    Sleep "Sleep" Fixed(&[N]) => VOID;
    NumericGlobalVariable "NumericGlobalVariable" Fixed(&[S]) => VOID;
    StringGlobalVariable "StringGlobalVariable" Fixed(&[S]) => VOID;
    // Output
    AsciiOutput "ASCIIOutput" Variadic(&[S], STR) => VOID;
    TextOutput "TextOutput" Variadic(&[S], STR) => VOID;
    LogOutput "LogOutput" Fixed(&[S, S]) => VOID;
    AsciiDelete "ASCIIDelete" Fixed(&[S]) => VOID;
    SetOutputCharacterSet "SetOutputCharacterSet" Fixed(&[S, S]) => VOID;
    SetOutputEscapeDoubleQuote "SetOutputEscapeDoubleQuote" Fixed(&[S, N]) => VOID;
    FileExists "FileExists" Fixed(&[S]) => NUM;
    // Conversion
    NumberToString "NumberToString" Fixed(&[N]) => STR;
    NumberToStringEx "NumberToStringEx" Fixed(&[N, S, S, S]) => STR;
    StringToNumber "StringToNumber" Fixed(&[S]) => NUM;
    StringToNumberEx "StringToNumberEx" Fixed(&[S, S, S]) => NUM;
    Expand "Expand" Fixed(&[S]) => STR;
    Rand "RAND" Fixed(&[]) => NUM;
    Now "NOW" Fixed(&[]) => NUM;
    Today "TODAY" Optional(&[N], 0) => STR;
    Date "DATE" Optional(&[N, N], 1) => STR;
    Dayno "DAYNO" Fixed(&[S]) => NUM;
    Timst "TIMST" Optional(&[N, S, N], 2) => STR;
    Timvl "TIMVL" Optional(&[N, S, N], 2) => NUM;
    Day "DAY" Fixed(&[S]) => NUM;
    Month "MONTH" Fixed(&[S]) => NUM;
    Year "YEAR" Fixed(&[S]) => NUM;
    ParseDate "ParseDate" Optional(&[S, S, N], 2) => NUM;
    FormatDate "FormatDate" Optional(&[N, S, N], 2) => STR;
    // Cells
    CellGetN "CellGetN" Variadic(&[S], STR) => NUM;
    CellGetS "CellGetS" Variadic(&[S], STR) => STR;
    CellPutN "CellPutN" Variadic(&[N, S], STR) => VOID;
    CellPutS "CellPutS" Variadic(&[S, S], STR) => VOID;
    CellPutProportionalSpread "CellPutProportionalSpread" Variadic(&[N, S], STR) => VOID;
    CellIncrementN "CellIncrementN" Variadic(&[N, S], STR) => VOID;
    CellIsUpdateable "CellIsUpdateable" Variadic(&[S], STR) => NUM;
    CubeClearData "CubeClearData" Fixed(&[S]) => VOID;
    // Cubes
    CubeCreate "CubeCreate" Variadic(&[S, S], STR) => VOID;
    CubeDestroy "CubeDestroy" Fixed(&[S]) => VOID;
    CubeExists "CubeExists" Fixed(&[S]) => NUM;
    CubeSetLogChanges "CubeSetLogChanges" Fixed(&[S, N]) => VOID;
    CubeGetLogChanges "CubeGetLogChanges" Fixed(&[S]) => NUM;
    CubeRuleDestroy "CubeRuleDestroy" Fixed(&[S]) => VOID;
    // Dimensions
    DimensionCreate "DimensionCreate" Fixed(&[S]) => VOID;
    DimensionDestroy "DimensionDestroy" Fixed(&[S]) => VOID;
    DimensionExists "DimensionExists" Fixed(&[S]) => NUM;
    DimensionElementInsert "DimensionElementInsert" Fixed(&[S, S, S, S]) => VOID;
    DimensionElementInsertDirect "DimensionElementInsertDirect" Fixed(&[S, S, S, S]) => VOID;
    DimensionElementDelete "DimensionElementDelete" Fixed(&[S, S]) => VOID;
    DimensionElementDeleteDirect "DimensionElementDeleteDirect" Fixed(&[S, S]) => VOID;
    DimensionElementComponentAdd "DimensionElementComponentAdd" Fixed(&[S, S, S, N]) => VOID;
    DimensionElementComponentAddDirect "DimensionElementComponentAddDirect" Fixed(&[S, S, S, N]) => VOID;
    DimensionElementComponentDelete "DimensionElementComponentDelete" Fixed(&[S, S, S]) => VOID;
    DimensionElementComponentDeleteDirect "DimensionElementComponentDeleteDirect" Fixed(&[S, S, S]) => VOID;
    DimensionDeleteAllElements "DimensionDeleteAllElements" Fixed(&[S]) => VOID;
    DimensionSortOrder "DimensionSortOrder" Fixed(&[S, S, S, S, S]) => VOID;
    HierarchySortOrder "HierarchySortOrder" Fixed(&[S, S, S, S, S, S]) => VOID;
    // Element information
    Dimix "DIMIX" Fixed(&[S, S]) => NUM;
    Dimnm "DIMNM" Fixed(&[S, N]) => STR;
    Dimsiz "DIMSIZ" Fixed(&[S]) => NUM;
    Dtype "DTYPE" Fixed(&[S, S]) => STR;
    Ellev "ELLEV" Fixed(&[S, S]) => NUM;
    Elpar "ELPAR" Fixed(&[S, S, N]) => STR;
    Elparn "ELPARN" Fixed(&[S, S]) => NUM;
    Elcomp "ELCOMP" Fixed(&[S, S, N]) => STR;
    Elcompn "ELCOMPN" Fixed(&[S, S]) => NUM;
    Elisanc "ELISANC" Fixed(&[S, S, S]) => NUM;
    Elispar "ELISPAR" Fixed(&[S, S, S]) => NUM;
    Eliscomp "ELISCOMP" Fixed(&[S, S, S]) => NUM;
    Elweight "ELWEIGHT" Fixed(&[S, S, S]) => NUM;
    Tabdim "TABDIM" Fixed(&[S, N]) => STR;
    // Attributes
    Attrs "ATTRS" Fixed(&[S, S, S]) => STR;
    Attrn "ATTRN" Fixed(&[S, S, S]) => NUM;
    // (value, dimension, element, attribute[, language])
    AttrPutS "AttrPutS" Optional(&[S, S, S, S, S], 4) => VOID;
    AttrPutN "AttrPutN" Optional(&[N, S, S, S, S], 4) => VOID;
    // Localized values (dimension, [hierarchy,] element, attribute, language)
    AttrSl "AttrSL" Fixed(&[S, S, S, S]) => STR;
    AttrNl "AttrNL" Fixed(&[S, S, S, S]) => NUM;
    ElementAttrSl "ElementAttrSL" Fixed(&[S, S, S, S, S]) => STR;
    ElementAttrNl "ElementAttrNL" Fixed(&[S, S, S, S, S]) => NUM;
    AttrInsert "AttrInsert" Fixed(&[S, S, S, S]) => VOID;
    AttrDelete "AttrDelete" Fixed(&[S, S]) => VOID;
    ElementAttrInsert "ElementAttrInsert" Fixed(&[S, S, S, S, S]) => VOID;
    ElementAttrDelete "ElementAttrDelete" Fixed(&[S, S, S]) => VOID;
    HierarchyElementPrincipalName "HierarchyElementPrincipalName" Fixed(&[S, S, S]) => STR;
    // Subsets
    SubsetCreate "SubsetCreate" Optional(&[S, S, N], 2) => VOID;
    SubsetDestroy "SubsetDestroy" Fixed(&[S, S]) => VOID;
    SubsetExists "SubsetExists" Fixed(&[S, S]) => NUM;
    SubsetElementInsert "SubsetElementInsert" Fixed(&[S, S, S, N]) => VOID;
    SubsetElementDelete "SubsetElementDelete" Fixed(&[S, S, N]) => VOID;
    SubsetDeleteAllElements "SubsetDeleteAllElements" Fixed(&[S, S]) => VOID;
    SubsetMdxSet "SubsetMDXSet" Fixed(&[S, S, S]) => VOID;
    SubsetGetSize "SubsetGetSize" Fixed(&[S, S]) => NUM;
    SubsetGetElementName "SubsetGetElementName" Fixed(&[S, S, N]) => STR;
    SubsetElementExists "SubsetElementExists" Fixed(&[S, S, S]) => NUM;
    SubsetElementGetIndex "SubsetElementGetIndex" Fixed(&[S, S, S, N]) => NUM;
    SubsetIsAllSet "SubsetIsAllSet" Fixed(&[S, S, N]) => VOID;
    SubsetMdxGet "SubsetMDXGet" Fixed(&[S, S]) => STR;
    // Display settings of a subset, which holds none here.
    SubsetAliasSet "SubsetAliasSet" Fixed(&[S, S, S]) => VOID;
    SubsetExpandAboveSet "SubsetExpandAboveSet" Fixed(&[S, S, N]) => VOID;
    SubsetFormatStyleSet "SubsetFormatStyleSet" Fixed(&[S, S, S]) => VOID;
    // Views
    ViewCreate "ViewCreate" Optional(&[S, S, N], 2) => VOID;
    ViewDestroy "ViewDestroy" Fixed(&[S, S]) => VOID;
    ViewExists "ViewExists" Fixed(&[S, S]) => NUM;
    ViewSubsetAssign "ViewSubsetAssign" Fixed(&[S, S, S, S]) => VOID;
    ViewColumnDimensionSet "ViewColumnDimensionSet" Fixed(&[S, S, S, N]) => VOID;
    ViewRowDimensionSet "ViewRowDimensionSet" Fixed(&[S, S, S, N]) => VOID;
    ViewTitleDimensionSet "ViewTitleDimensionSet" Fixed(&[S, S, S]) => VOID;
    ViewTitleElementSet "ViewTitleElementSet" Fixed(&[S, S, S, N]) => VOID;
    ViewExtractSkipZeroesSet "ViewExtractSkipZeroesSet" Fixed(&[S, S, N]) => VOID;
    ViewExtractSkipCalcsSet "ViewExtractSkipCalcsSet" Fixed(&[S, S, N]) => VOID;
    ViewExtractSkipRuleValuesSet "ViewExtractSkipRuleValuesSet" Fixed(&[S, S, N]) => VOID;
    ViewZeroOut "ViewZeroOut" Fixed(&[S, S]) => VOID;
    ViewSuppressZeroesSet "ViewSuppressZeroesSet" Fixed(&[S, S, N]) => VOID;
    ViewColumnSuppressZeroesSet "ViewColumnSuppressZeroesSet" Fixed(&[S, S, N]) => VOID;
    ViewRowSuppressZeroesSet "ViewRowSuppressZeroesSet" Fixed(&[S, S, N]) => VOID;
    ViewCreateByMdx "ViewCreateByMDX" Optional(&[S, S, S, N], 3) => VOID;
    ViewMdxSet "ViewMDXSet" Fixed(&[S, S, S]) => VOID;
    ViewExtractSkipConsolidatedStringsSet "ViewExtractSkipConsolidatedStringsSet" Fixed(&[S, S, N]) => VOID;
    // A private object of the user's made public: (cube, view, its private
    // subsets too, over one that is there), (dimension, subset, over ...).
    PublishView "PublishView" Fixed(&[S, S, N, N]) => VOID;
    PublishSubset "PublishSubset" Fixed(&[S, S, N]) => VOID;
    // Hierarchies (dimension, hierarchy, ...)
    HierarchyExists "HierarchyExists" Fixed(&[S, S]) => NUM;
    HierarchyCreate "HierarchyCreate" Fixed(&[S, S]) => VOID;
    HierarchyDestroy "HierarchyDestroy" Fixed(&[S, S]) => VOID;
    HierarchyElementInsert "HierarchyElementInsert" Fixed(&[S, S, S, S, S]) => VOID;
    HierarchyElementInsertDirect "HierarchyElementInsertDirect" Fixed(&[S, S, S, S, S]) => VOID;
    HierarchyElementDelete "HierarchyElementDelete" Fixed(&[S, S, S]) => VOID;
    HierarchyElementDeleteDirect "HierarchyElementDeleteDirect" Fixed(&[S, S, S]) => VOID;
    HierarchyElementComponentAdd "HierarchyElementComponentAdd" Fixed(&[S, S, S, S, N]) => VOID;
    HierarchyElementComponentAddDirect "HierarchyElementComponentAddDirect" Fixed(&[S, S, S, S, N]) => VOID;
    HierarchyElementComponentDelete "HierarchyElementComponentDelete" Fixed(&[S, S, S, S]) => VOID;
    HierarchyElementComponentDeleteDirect "HierarchyElementComponentDeleteDirect" Fixed(&[S, S, S, S]) => VOID;
    HierarchyDeleteAllElements "HierarchyDeleteAllElements" Fixed(&[S, S]) => VOID;
    HierarchyElementExists "HierarchyElementExists" Fixed(&[S, S, S]) => NUM;
    HierarchySubsetCreate "HierarchySubsetCreate" Optional(&[S, S, S, N], 3) => VOID;
    HierarchySubsetDestroy "HierarchySubsetDestroy" Fixed(&[S, S, S]) => VOID;
    HierarchySubsetExists "HierarchySubsetExists" Fixed(&[S, S, S]) => NUM;
    HierarchySubsetElementInsert "HierarchySubsetElementInsert" Fixed(&[S, S, S, S, N]) => VOID;
    HierarchySubsetMdxSet "HierarchySubsetMDXSet" Fixed(&[S, S, S, S]) => VOID;
    HierarchySubsetGetSize "HierarchySubsetGetSize" Fixed(&[S, S, S]) => NUM;
    HierarchySubsetGetElementName "HierarchySubsetGetElementName" Fixed(&[S, S, S, N]) => STR;
    HierarchySubsetElementDelete "HierarchySubsetElementDelete" Fixed(&[S, S, S, N]) => VOID;
    HierarchySubsetDeleteAllElements "HierarchySubsetDeleteAllElements" Fixed(&[S, S, S]) => VOID;
    HierarchySubsetElementExists "HierarchySubsetElementExists" Fixed(&[S, S, S, S]) => NUM;
    HierarchySubsetElementGetIndex "HierarchySubsetElementGetIndex" Fixed(&[S, S, S, S, N]) => NUM;
    HierarchySubsetIsAllSet "HierarchySubsetIsAllSet" Fixed(&[S, S, S, N]) => VOID;
    HierarchySubsetMdxGet "HierarchySubsetMDXGet" Fixed(&[S, S, S]) => STR;
    HierarchySubsetAliasSet "HierarchySubsetAliasSet" Fixed(&[S, S, S, S]) => VOID;
    // Elements by hierarchy (dimension, hierarchy, ...)
    ElementIndex "ElementIndex" Fixed(&[S, S, S]) => NUM;
    ElementName "ElementName" Fixed(&[S, S, N]) => STR;
    ElementCount "ElementCount" Fixed(&[S, S]) => NUM;
    ElementType "ElementType" Fixed(&[S, S, S]) => STR;
    ElementLevel "ElementLevel" Fixed(&[S, S, S]) => NUM;
    ElementParent "ElementParent" Fixed(&[S, S, S, N]) => STR;
    ElementParentCount "ElementParentCount" Fixed(&[S, S, S]) => NUM;
    ElementComponent "ElementComponent" Fixed(&[S, S, S, N]) => STR;
    ElementComponentCount "ElementComponentCount" Fixed(&[S, S, S]) => NUM;
    ElementIsAncestor "ElementIsAncestor" Fixed(&[S, S, S, S]) => NUM;
    ElementIsParent "ElementIsParent" Fixed(&[S, S, S, S]) => NUM;
    ElementIsComponent "ElementIsComponent" Fixed(&[S, S, S, S]) => NUM;
    ElementWeight "ElementWeight" Fixed(&[S, S, S, S]) => NUM;
    ElementAttrS "ElementAttrS" Fixed(&[S, S, S, S]) => STR;
    ElementAttrN "ElementAttrN" Fixed(&[S, S, S, S]) => NUM;
    ElementAttrPutS "ElementAttrPutS" Optional(&[S, S, S, S, S, S], 5) => VOID;
    ElementAttrPutN "ElementAttrPutN" Optional(&[N, S, S, S, S, S], 5) => VOID;
    PrincipalName "DimensionElementPrincipalName" Fixed(&[S, S]) => STR;
    // More objects
    // (name, MDX, [dimension or temporary flag], [temporary flag])
    SubsetCreateByMdx "SubsetCreateByMDX" Variadic(&[S, S], None) => VOID;
    CubeDimensionCountGet "CubeDimensionCountGet" Fixed(&[S]) => NUM;
    RuleLoadFromFile "RuleLoadFromFile" Fixed(&[S, S]) => VOID;
    WildcardFileSearch "WildcardFileSearch" Fixed(&[S, S]) => STR;
    // Security
    AddClient "AddClient" Fixed(&[S]) => VOID;
    DeleteClient "DeleteClient" Fixed(&[S]) => VOID;
    AddGroup "AddGroup" Fixed(&[S]) => VOID;
    DeleteGroup "DeleteGroup" Fixed(&[S]) => VOID;
    AssignClientToGroup "AssignClientToGroup" Fixed(&[S, S]) => VOID;
    RemoveClientFromGroup "RemoveClientFromGroup" Fixed(&[S, S]) => VOID;
    // Housekeeping without an equivalent (data is always persistent,
    // rules need no feeders, security applies at once)
    NoOp "SaveDataAll" Variadic(&[], None) => VOID;
    // Serializes the processes that name the same lock until they commit:
    // a cube's name locks the cube (cluster-wide, at its shard leader), any
    // other name is a lock of this node.
    Synchronized "Synchronized" Fixed(&[S]) => VOID;
    // Here only (see run/extensions.rs). Arrays, by a handle:
    ArrayCreateN "ArrayCreateN" Optional(&[N], 0) => NUM;
    ArrayCreateS "ArrayCreateS" Optional(&[N], 0) => NUM;
    ArrayPushN "ArrayPushN" Fixed(&[N, N]) => VOID;
    ArrayPushS "ArrayPushS" Fixed(&[N, S]) => VOID;
    ArrayGetN "ArrayGetN" Fixed(&[N, N]) => NUM;
    ArrayGetS "ArrayGetS" Fixed(&[N, N]) => STR;
    ArraySetN "ArraySetN" Fixed(&[N, N, N]) => VOID;
    ArraySetS "ArraySetS" Fixed(&[N, N, S]) => VOID;
    ArraySize "ArraySize" Fixed(&[N]) => NUM;
    ArrayClear "ArrayClear" Fixed(&[N]) => VOID;
    ArrayDestroy "ArrayDestroy" Fixed(&[N]) => VOID;
    ArraySort "ArraySort" Optional(&[N, N], 1) => VOID;
    ArrayFindN "ArrayFindN" Fixed(&[N, N]) => NUM;
    ArrayFindS "ArrayFindS" Fixed(&[N, S]) => NUM;
    ArraySum "ArraySum" Fixed(&[N]) => NUM;
    ArraySplit "ArraySplit" Fixed(&[S, S]) => NUM;
    ArrayJoin "ArrayJoin" Fixed(&[N, S]) => STR;
    // Processes started beside the run, and waited for:
    AsyncExecuteProcess "AsyncExecuteProcess" Pairs(&[S]) => NUM;
    JoinAsyncExecuteProcess "JoinAsyncExecuteProcess" Optional(&[N, N], 1) => NUM;
    AsyncExecuteProcessResult "AsyncExecuteProcessResult" Fixed(&[N]) => NUM;
    // What the run has changed so far is committed:
    ProcessCommit "ProcessCommit" Fixed(&[]) => VOID;
    // A slice of a cube copied onto other elements, a lot at a time:
    CubeSliceCopy "CubeSliceCopy" Variadic(&[S, S, S], STR) => NUM;
    SecurityRefresh "SecurityRefresh" Fixed(&[]) => VOID;
    // Security
    ElementSecurityPut "ElementSecurityPut" Fixed(&[S, S, S, S]) => VOID;
    ElementSecurityGet "ElementSecurityGet" Fixed(&[S, S, S]) => STR;
    SecurityOverlayCreateGlobalDefault "SecurityOverlayCreateGlobalDefault" Fixed(&[S, S]) => VOID;
    SecurityOverlayDestroyGlobalDefault "SecurityOverlayDestroyGlobalDefault" Fixed(&[S]) => VOID;
    SecurityOverlayGlobalLockCell "SecurityOverlayGlobalLockCell" Variadic(&[N, S], STR) => VOID;
    SecurityOverlayGlobalLockNode "SecurityOverlayGlobalLockNode" Variadic(&[N, S], STR) => VOID;
    AssignClientPassword "AssignClientPassword" Fixed(&[S, S]) => VOID;
    CubeDataReservationAcquire "CubeDataReservationAcquire" Optional(&[S, S, N, S, S], 4) => NUM;
    CubeDataReservationRelease "CubeDataReservationRelease" Optional(&[S, S, S, S], 3) => NUM;
    CubeDataReservationReleaseAll "CubeDataReservationReleaseAll" Optional(&[S, S, S, S], 3) => VOID;
    CubeDataReservationGet "CubeDataReservationGet" Fixed(&[N, S, S, S]) => STR;
    CubeDataReservationGetConflicts "CubeDataReservationGetConflicts" Optional(&[N, S, S, S, S], 4) => STR;
    CellSecurityCubeCreate "CellSecurityCubeCreate" Fixed(&[S, S]) => NUM;
    CellSecurityCubeDestroy "CellSecurityCubeDestroy" Fixed(&[S]) => NUM;
    CellSecurityPut "CellSecurityPut" Variadic(&[S, S], STR) => VOID;
    CellSecurityGet "CellSecurityGet" Variadic(&[S], STR) => STR;
    RefreshMdxHierarchy "RefreshMdxHierarchy" Optional(&[S, S], 0) => VOID;
    // ODBC (the connections are shared by the run's processes)
    OdbcOpen "ODBCOpen" Fixed(&[S, S, S]) => VOID;
    OdbcOpenEx "ODBCOpenEx" Fixed(&[S, S, S, N]) => VOID;
    OdbcOutput "ODBCOutput" Variadic(&[S, S], STR) => VOID;
    OdbcClose "ODBCClose" Fixed(&[S]) => VOID;
    SetOdbcUnicode "SetODBCUnicodeInterface" Optional(&[N], 0) => VOID;
    // Cells hold no value of their own for "undefined": it is 0.
    UndefinedCellValue "UndefinedCellValue" Optional(&[S], 0) => NUM;
    IsUndefinedCellValue "IsUndefinedCellValue" Optional(&[N, S], 1) => NUM;
    HierarchyHasOrphanedLeaves "HierarchyHasOrphanedLeaves" Fixed(&[S, S]) => NUM;
    CubeSetIsVirtual "CubeSetIsVirtual" Fixed(&[S, N]) => VOID;
    // Not supported yet: compile, report a minor error when run
    Unsupported "SwapAliasWithPrincipalName" Variadic(&[], None) => VOID;
    // Session
    GetProcessName "GetProcessName" Fixed(&[]) => STR;
    // The sandbox the run's cell functions work in ('' is the base data)
    ServerActiveSandboxSet "ServerActiveSandboxSet" Fixed(&[S]) => VOID;
    ServerActiveSandboxGet "ServerActiveSandboxGet" Fixed(&[]) => STR;
    ClientUser { crate::compat::CLIENT_USER } Fixed(&[]) => STR;
    // The run's cell functions use the active sandbox only while this is 1.
    GetUseActiveSandboxProperty "GetUseActiveSandboxProperty" Fixed(&[]) => NUM;
    SetUseActiveSandboxProperty "SetUseActiveSandboxProperty" Fixed(&[N]) => VOID;
    ServerSandboxExists "ServerSandboxExists" Fixed(&[S]) => NUM;
    ServerSandboxGet "ServerSandboxGet" Fixed(&[N]) => STR;
    ServerSandboxListCountGet "ServerSandboxListCountGet" Fixed(&[]) => NUM;
    ServerSandboxesDelete "ServerSandboxesDelete" Optional(&[S, S, S], 1) => VOID;
    ServerShutDown "ServerShutDown" Fixed(&[N]) => VOID;
    // Cube and dimension attributes (}CubeAttributes, }DimensionAttributes)
    CubeAttrInsert "CubeAttrInsert" Fixed(&[S, S, S]) => VOID;
    CubeAttrDelete "CubeAttrDelete" Fixed(&[S]) => VOID;
    CubeAttrPutS "CubeAttrPutS" Fixed(&[S, S, S]) => VOID;
    CubeAttrPutN "CubeAttrPutN" Fixed(&[N, S, S]) => VOID;
    CubeAttrS "CubeAttrS" Fixed(&[S, S]) => STR;
    CubeAttrN "CubeAttrN" Fixed(&[S, S]) => NUM;
    DimensionAttrInsert "DimensionAttrInsert" Fixed(&[S, S, S]) => VOID;
    DimensionAttrDelete "DimensionAttrDelete" Fixed(&[S]) => VOID;
    DimensionAttrPutS "DimensionAttrPutS" Fixed(&[S, S, S]) => VOID;
    DimensionAttrPutN "DimensionAttrPutN" Fixed(&[N, S, S]) => VOID;
    DimensionAttrS "DimensionAttrS" Fixed(&[S, S]) => STR;
    DimensionAttrN "DimensionAttrN" Fixed(&[S, S]) => NUM;
    // A consolidation without children, added at once (dimension,
    // [hierarchy,] insertion point, name).
    DimensionTopElementInsert "DimensionTopElementInsert" Fixed(&[S, S, S]) => VOID;
    HierarchyTopElementInsert "HierarchyTopElementInsert" Fixed(&[S, S, S, S]) => VOID;
    HierarchyContainsAllLeaves "HierarchyContainsAllLeaves" Fixed(&[S, S]) => NUM;
    CubeTimeLastUpdated "CubeTimeLastUpdated" Fixed(&[S]) => NUM;
    CubeRuleAppend "CubeRuleAppend" Optional(&[S, S, N], 2) => VOID;
    // Direct changes apply at once here: nothing to update.
    DimensionUpdateDirect "DimensionUpdateDirect" Fixed(&[S]) => VOID;
    GetProcessErrorFilename "GetProcessErrorFilename" Fixed(&[]) => STR;
    GetProcessErrorFileDirectory "GetProcessErrorFileDirectory" Fixed(&[]) => STR;
    // (locale, time zone, unit, style, type): the formatter's index.
    NewDateFormatter "NewDateFormatter" Optional(&[S, S, S, S, S], 0) => NUM;
    // What a drill process returns: a view of a cube, or the rows of its
    // data source.
    ReturnViewHandle "ReturnViewHandle" Fixed(&[S, S]) => VOID;
    ReturnSqlTableHandle "ReturnSQLTableHandle" Fixed(&[]) => VOID;
}

/// Further names of the no-op and unsupported functions.
static ALIASES: &[(&str, &str)] = &[
    ("cubesavedata", "savedataall"),
    ("cubeprocessfeeders", "savedataall"),
    ("cubeunload", "savedataall"),
    ("deleteallpersistentfeeders", "savedataall"),
    ("setchoreverbosemessages", "savedataall"),
    ("setinputcharacterset", "savedataall"),
    ("dimensiontopelementinsertdirect", "dimensiontopelementinsert"),
    ("hierarchytopelementinsertdirect", "hierarchytopelementinsert"),
    ("subsetcreatebymdx", "subsetcreatebymdx"),
];

/// Pure functions shared with rules, by uppercase name.
static PURE: &[&str] = &[
    "ABS", "ROUND", "INT", "SQRT", "LN", "EXP", "LOG", "SIGN", "ISUND", "ROUNDP", "MOD", "MIN", "MAX", "UNDEF", "STR",
    "NUMBR", "LONG", "SUBST", "DELET", "SCAN", "TRIM", "UPPER", "LOWER", "CAPIT", "CHAR", "CODE", "FILL", "INSRT",
    "DATES", "SIN", "COS", "TAN", "ASIN", "ACOS", "ATAN", "FV", "PV", "PAYMT", "CODEW", "CHARW", "TIME",
];

fn table() -> &'static (Vec<Spec>, HashMap<String, Func>) {
    static TABLE: OnceLock<(Vec<Spec>, HashMap<String, Func>)> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut specs: Vec<Spec> = NAMED.to_vec();
        for name in PURE {
            let (args, ret) = saltydb_core::scalar::signature(name).expect("pure function signature");
            let tys: Vec<Ty> = args
                .iter()
                .map(|a| match a {
                    saltydb_core::scalar::Returns::Num => Ty::Num,
                    saltydb_core::scalar::Returns::Str => Ty::Str,
                })
                .collect();
            let ret = match ret {
                saltydb_core::scalar::Returns::Num => Ty::Num,
                saltydb_core::scalar::Returns::Str => Ty::Str,
            };
            specs.push(Spec {
                name,
                args: Fixed(Box::leak(tys.into_boxed_slice())),
                ret: Some(ret),
                op: Builtin::Pure,
            });
        }
        // Alternative spellings.
        let mut index: HashMap<String, Func> =
            specs.iter().enumerate().map(|(i, s)| (s.name.to_ascii_lowercase(), Func(i as u16))).collect();
        for (alias, of) in ALIASES {
            if let Some(f) = index.get(*of).copied() {
                index.insert(alias.to_string(), f);
            }
        }
        (specs, index)
    })
}

pub fn lookup(name: &str) -> Option<Func> {
    table().1.get(&name.to_ascii_lowercase()).copied()
}

pub fn spec(f: Func) -> &'static Spec {
    &table().0[f.0 as usize]
}

/// Every function, by its own name (not its other spellings).
pub fn specs() -> &'static [Spec] {
    &table().0
}

/// The variable type a global variable declaration introduces.
pub fn declares_global(f: Func) -> Option<Ty> {
    match spec(f).op {
        // (Session variables live as long as the run here: a session's
        // processes share nothing else between requests.)
        Builtin::NumericGlobalVariable | Builtin::NumericSessionVariable => Some(Ty::Num),
        Builtin::StringGlobalVariable | Builtin::StringSessionVariable => Some(Ty::Str),
        _ => None,
    }
}

/// Functions that change cells (not allowed in the Metadata procedure).
pub fn is_cell_write(op: Builtin) -> bool {
    matches!(
        op,
        Builtin::CellPutN
            | Builtin::CellPutS
            | Builtin::CellIncrementN
            | Builtin::CellPutProportionalSpread
            | Builtin::CubeClearData
            | Builtin::ViewZeroOut
    )
}

/// Functions whose failure aborts the process, as on the reference server
/// (of the others a failed statement is skipped).
pub fn aborts(op: Builtin) -> bool {
    use Builtin::*;
    matches!(
        op,
        CubeCreate
            | CubeDestroy
            | CubeSetLogChanges
            | CubeGetLogChanges
            | CubeDimensionCountGet
            | CubeRuleAppend
            | RuleLoadFromFile
            | DimensionCreate
            | DimensionDestroy
            | DimensionSortOrder
            | HierarchySortOrder
            | DimensionUpdateDirect
            | DimensionTopElementInsert
            | HierarchyTopElementInsert
            | HierarchyCreate
            | HierarchyDestroy
            | SubsetCreate
            | SubsetCreateByMdx
            | SubsetDestroy
            | SubsetElementInsert
            | SubsetElementDelete
            | SubsetDeleteAllElements
            | SubsetGetSize
            | SubsetGetElementName
            | SubsetElementGetIndex
            | HierarchySubsetCreate
            | HierarchySubsetDestroy
            | HierarchySubsetElementInsert
            | HierarchySubsetElementDelete
            | HierarchySubsetDeleteAllElements
            | HierarchySubsetGetSize
            | HierarchySubsetGetElementName
            | HierarchySubsetElementGetIndex
            | ViewCreate
            | ViewCreateByMdx
            | ViewDestroy
            | ViewSubsetAssign
            | ViewColumnDimensionSet
            | ViewRowDimensionSet
            | ViewTitleDimensionSet
            | ViewTitleElementSet
            | ViewExtractSkipZeroesSet
            | ViewExtractSkipCalcsSet
            | ViewExtractSkipRuleValuesSet
            | ViewExtractSkipConsolidatedStringsSet
            | ViewSuppressZeroesSet
            | ViewColumnSuppressZeroesSet
            | ViewRowSuppressZeroesSet
            | ViewZeroOut
            | PublishView
            | PublishSubset
            | CubeSetIsVirtual
            | CellSecurityCubeCreate
            | CellSecurityCubeDestroy
            | SecurityOverlayCreateGlobalDefault
            | SecurityOverlayDestroyGlobalDefault
            | ServerActiveSandboxSet
            | ReturnViewHandle
    )
}

/// Functions that change dimensions at the end of the procedure; only
/// allowed in the Prolog and Metadata procedures.
pub fn is_deferred_metadata(op: Builtin) -> bool {
    matches!(
        op,
        Builtin::DimensionElementInsert
            | Builtin::DimensionElementDelete
            | Builtin::DimensionElementComponentAdd
            | Builtin::DimensionElementComponentDelete
            | Builtin::DimensionDeleteAllElements
            | Builtin::HierarchyElementInsert
            | Builtin::HierarchyElementDelete
            | Builtin::HierarchyElementComponentAdd
            | Builtin::HierarchyElementComponentDelete
            | Builtin::HierarchyDeleteAllElements
    )
}
