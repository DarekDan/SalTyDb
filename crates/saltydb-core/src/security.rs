//! Users, groups and object security (the reference server model).
//!
//! * Users are the elements of `}Clients`, groups the elements of
//!   `}Groups`; membership is the `}ClientGroups` cube (a cell holding the
//!   group name). These control objects are created when the first user or
//!   group is defined, together with `}Cubes` and `}Dimensions`, which list
//!   the database's cubes and dimensions and are kept in step with them (so
//!   security cubes keep their cells when objects are added or removed).
//! * Members of `ADMIN` may do anything. Everyone else needs rights from
//!   the security cubes, as in the reference server:
//!   - `}CubeSecurity` (`}Cubes` x `}Groups`), `}DimensionSecurity`
//!     (`}Dimensions` x `}Groups`), `}ElementSecurity_<dim>` (`<dim>` x
//!     `}Groups`) with `NONE`, `READ`, `WRITE`, `RESERVE`, `LOCK`, `ADMIN`;
//!   - while a security cube does not exist, the objects it would govern
//!     are fully accessible; once it exists, objects without an entry for
//!     any of the user's groups are `NONE`.
//! * Model changes need `ADMIN` (or `DataAdmin`); user and group management
//!   needs `ADMIN` or `SecurityAdmin`.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::cube::Cube;
use crate::dimension::ElementId;
use crate::model::Model;
use crate::name::NameKey;
use crate::value::CellValue;

pub const CLIENTS: &str = "}Clients";
pub const GROUPS: &str = "}Groups";
pub const CLIENT_GROUPS: &str = "}ClientGroups";
pub const CUBES: &str = "}Cubes";
pub const DIMENSIONS: &str = "}Dimensions";
/// Property control cubes (`}Cubes` / `}Dimensions` x their property
/// dimension, string cells), as on the reference server.
pub const CUBE_PROPERTIES: &str = "}CubeProperties";
pub const DIMENSION_PROPERTIES: &str = "}DimensionProperties";
/// The properties, in the reference server's order.
pub const CUBE_PROPERTY_NAMES: &[&str] = &[
    "REPSTATUS",
    "SYNCVIEWS",
    "SYNCRULE",
    "DEMANDLOAD",
    "TIME_DIMENSION",
    "MEASURES_DIMENSION",
    "LOCK",
    "VMT",
    "VMM",
    "REPSRCNAME",
    "REPLICATION",
    "LOGGING",
    "VIRTUALCUBE",
    "PROVIDER",
    "LOCATION",
    "DATASOURCE",
    "CATALOG",
    "USERID",
    "PASSWORD",
    "SAPCLIENTID",
    "SAPCLIENTLANG",
    "PROVIDERSTRING",
    "SAPVARIABLESCLAUSE",
    "SLICERMEMBERS",
    "DATARESERVATIONMODE",
    "CALCULATIONTHRESHOLD",
    "ALLOW_PERSISTENT_HOLDS",
    "RULE_STATS",
    "MAINTAIN_DETAILED_FEEDER_MEMORY_STATS",
];
/// User properties: `}Clients` x `}ClientProperties`.
pub const CLIENT_PROPERTIES: &str = "}ClientProperties";
/// The properties (numeric when `true`), in the reference server's order.
pub const CLIENT_PROPERTY_NAMES: &[(&str, bool)] = &[
    ("ReadOnlyUser", true),
    ("MaximumPorts", true),
    ("PasswordLastTimeUpdated", false),
    ("PasswordExpirationDays", false),
    ("PASSWORD", false),
    ("STATUS", false),
    ("UniqueID", false),
    ("GroupAssociations", false),
    ("IsDisabled", true),
];
/// Hierarchy properties: `}Dimensions` x `}Hierarchies` x `}HierarchyProperties`.
pub const HIERARCHY_PROPERTIES: &str = "}HierarchyProperties";
pub const HIERARCHIES: &str = "}Hierarchies";
/// Levels with a name in `}HierarchyProperties` (`level000` ... `level020`).
pub const HIERARCHY_LEVELS: usize = 21;
pub const DIMENSION_PROPERTY_NAMES: &[&str] = &[
    "REPLICATION",
    "REPSRCNAME",
    "LOCK",
    "DEFAULT_HIERARCHY",
    "DEMANDLOAD",
    "SORTELEMENTSTYPE",
    "SORTCOMPONENTSTYPE",
    "SORTELEMENTSSENSE",
    "SORTCOMPONENTSSENSE",
    "LAST_TIME_UPDATED",
    "SYNCATTRIBUTES",
    "SYNCSUBSETS",
    "REPSTATUS",
    "LASTREPSYNCCHANGEDTIME",
    "VISIBILITY",
    "ALLLEAVESHIERARCHYNAME",
];
/// Cube and dimension attributes: `}Cubes` / `}Dimensions` x these.
pub const CUBE_ATTRIBUTES: &str = "}CubeAttributes";
pub const DIMENSION_ATTRIBUTES: &str = "}DimensionAttributes";
/// Capability security: `}Features` x `}Permissions` x `}Groups`, cells
/// `GRANT` or `DENY` (empty: granted), as on the reference server.
pub const CAPABILITIES: &str = "}Capabilities";
pub const FEATURES: &str = "}Features";
pub const PERMISSIONS: &str = "}Permissions";
pub const FEATURE_NAMES: &[&str] = &[
    "RunServerExplorer",
    "UsePersonalWorkspaceWritebackMode",
    "UseSandbox",
    "ManageDataReservation",
    "DataReservationOverride",
    "Consolidation TypeIn Spreading",
    "Allow Spreading",
    "Allow Export as Text",
];
pub const PERMISSION_NAMES: &[&str] = &["READ", "WRITE", "EXECUTE", "SET POLICY", "TRAVERSE"];
/// Application security: `}ApplicationEntries` x `}Groups`.
pub const APPLICATION_SECURITY: &str = "}ApplicationSecurity";
pub const APPLICATION_ENTRIES: &str = "}ApplicationEntries";
pub const CUBE_SECURITY: &str = "}CubeSecurity";
pub const DIMENSION_SECURITY: &str = "}DimensionSecurity";
pub const ELEMENT_SECURITY_PREFIX: &str = "}ElementSecurity_";
pub const PROCESSES: &str = "}Processes";
pub const PROCESS_SECURITY: &str = "}ProcessSecurity";
pub const CHORES: &str = "}Chores";
pub const CELL_SECURITY_PREFIX: &str = "}CellSecurity_";
pub const OVERLAY_PREFIX: &str = "}SecurityOverlayGlobal_";
pub const OVERLAY_DIMENSION: &str = "}SecurityOverlay";
pub const OVERLAY_ELEMENT: &str = "OverlayData";
pub const CHORE_SECURITY: &str = "}ChoreSecurity";
pub const ADMIN: &str = "ADMIN";
pub const DATA_ADMIN: &str = "DataAdmin";
pub const SECURITY_ADMIN: &str = "SecurityAdmin";
pub const OPERATIONS_ADMIN: &str = "OperationsAdmin";
/// Groups every security model starts with.
pub const DEFAULT_GROUPS: &[&str] = &[ADMIN, DATA_ADMIN, SECURITY_ADMIN, OPERATIONS_ADMIN];

/// Whether a control cube holds the security model: memberships, users'
/// properties, and the rights of groups on objects, elements and cells.
pub fn is_security_cube(cube: &str) -> bool {
    let k = cube.to_ascii_lowercase();
    [
        CLIENT_GROUPS,
        CLIENT_PROPERTIES,
        CUBE_SECURITY,
        DIMENSION_SECURITY,
        PROCESS_SECURITY,
        CHORE_SECURITY,
        APPLICATION_SECURITY,
        CAPABILITIES,
    ]
    .iter()
    .any(|c| k == c.to_ascii_lowercase())
        || [ELEMENT_SECURITY_PREFIX, CELL_SECURITY_PREFIX, OVERLAY_PREFIX]
            .iter()
            .any(|p| k.starts_with(&p.to_ascii_lowercase()))
}

/// Access rights, weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    None,
    Read,
    Write,
    Reserve,
    Lock,
    Admin,
}

impl Level {
    pub fn parse(s: &str) -> Level {
        match s.trim().to_ascii_uppercase().as_str() {
            "READ" => Level::Read,
            "WRITE" => Level::Write,
            "RESERVE" => Level::Reserve,
            "LOCK" => Level::Lock,
            "ADMIN" => Level::Admin,
            _ => Level::None,
        }
    }

    pub fn can_read(self) -> bool {
        self >= Level::Read
    }

    pub fn can_write(self) -> bool {
        self >= Level::Write
    }

    /// Whether the object may be locked (the lock action).
    pub fn can_lock(self) -> bool {
        self >= Level::Lock
    }
}

/// A user's account data (passwords are stored as hashes only).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct UserInfo {
    pub name: String,
    pub friendly_name: String,
    pub enabled: bool,
    /// PHC string (Argon2); `None` for users authenticated externally.
    #[serde(deserialize_with = "crate::stored::required")]
    pub password_hash: Option<String>,
    /// Tokens applications sign in with as this user (see [`ApiToken`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tokens: Vec<ApiToken>,
    /// When the password was last set (milliseconds since the Unix epoch;
    /// `Security.PasswordMaxAgeDays`).
    #[serde(deserialize_with = "crate::stored::required")]
    pub password_set_ms: Option<u64>,
    /// Hashes of the passwords before the current one, newest first: as
    /// many as `Security.PasswordHistory` asked for when the password was
    /// last set (none without it).
    pub earlier_passwords: Vec<String>,
    /// When the account was last in use (milliseconds since the Unix
    /// epoch): its last sign-in (noted at most once a day), its password
    /// last set, or when it was made or enabled again, whichever came last
    /// (`Security.MaxInactiveDays`).
    pub last_active_ms: u64,
}

impl UserInfo {
    /// Whether `password` is the current password or one of the `earlier`
    /// before it (`Security.PasswordHistory`), `verify` checking a
    /// password against a hash.
    pub fn had_password(&self, password: &str, earlier: usize, verify: impl Fn(&str, &str) -> bool) -> bool {
        self.password_hash.iter().chain(self.earlier_passwords.iter().take(earlier)).any(|h| verify(h, password))
    }
}

/// A token an application signs in with as a user (`Authorization: Bearer
/// <token>`). Only a hash of the token is kept; the token itself is shown
/// once, when it is made. It acts as the user does, with the user's groups
/// as they are at each request, and stops working when it expires, when it
/// is revoked, or when the user is disabled or deleted.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ApiToken {
    /// Public identifier (to list and revoke the token).
    pub id: String,
    /// What the token is for, as its maker named it.
    pub name: String,
    /// Hash of the token (hex SHA-256; the token is a long random secret).
    pub hash: String,
    pub created_ms: u64,
    /// When it stops working (milliseconds since the Unix epoch).
    #[serde(deserialize_with = "crate::stored::required")]
    pub expires_ms: Option<u64>,
}

/// The identity a request runs as, with per-request caches.
#[derive(Debug)]
pub struct Principal {
    pub user: String,
    pub groups: Vec<String>,
    /// Bypasses every check (ADMIN group, or security disabled).
    pub admin: bool,
    /// Element rights per dimension (see `ElementRights`).
    elements: RefCell<HashMap<NameKey, ElementRights>>,
    cubes: RefCell<HashMap<NameKey, Level>>,
    dimensions: RefCell<HashMap<NameKey, Level>>,
    /// The user's groups as elements of `}Groups`, for the `}Groups`
    /// dimension they were looked up in (by its address).
    group_ids: RefCell<Option<(usize, std::sync::Arc<[ElementId]>)>>,
    /// What is known of the user's cell rights per cell security cube (by
    /// its address), between one asker and the next: a query masks cells
    /// by them, the server then marks the cellset's cells by them, a write
    /// checks its cells by them. (Taken out by the asker, put back when it
    /// is done.)
    cell_rights: RefCell<Vec<(std::sync::Arc<Cube>, Box<CellRights>)>>,
}

/// One user's rights on the elements of one dimension, worked out as they
/// are asked for.
#[derive(Default, Debug)]
struct ElementRights {
    /// `}ElementSecurity_<dim>` (`None`: the elements are not secured).
    cube: Option<std::sync::Arc<Cube>>,
    /// Elements asked about cell by cell so far.
    asked: usize,
    /// Every element's level, from one pass over the security cube's stored
    /// cells (once many elements are asked about, and the cube has no
    /// rules); an element without an entry has `NONE`.
    table: Option<rustc_hash::FxHashMap<ElementId, Level>>,
    /// Levels read cell by cell: the level, and whether it is exact (a check
    /// stops at the first group that gives what it needs: then the level is
    /// only known to be at least that).
    known: rustc_hash::FxHashMap<ElementId, (Level, bool)>,
}

/// Elements asked about cell by cell before the security cube may be read
/// in one pass instead (a listing or a set filter asks about all of them):
/// once the cells read so far come to an eighth of the rights stored.
const ELEMENT_SCAN_AFTER: usize = 64;

impl Clone for Principal {
    fn clone(&self) -> Self {
        Principal::new(self.user.clone(), self.groups.clone(), self.admin)
    }
}

impl Principal {
    pub fn new(user: String, groups: Vec<String>, admin: bool) -> Principal {
        Principal {
            user,
            groups,
            admin,
            elements: RefCell::new(HashMap::new()),
            cubes: RefCell::new(HashMap::new()),
            dimensions: RefCell::new(HashMap::new()),
            group_ids: RefCell::new(None),
            cell_rights: RefCell::new(Vec::new()),
        }
    }

    /// Everything allowed (security disabled, internal work).
    pub fn system() -> Principal {
        Principal::new("Admin".into(), vec![ADMIN.into()], true)
    }

    /// The groups of a user, from `}ClientGroups`.
    pub fn for_user(model: &Model, user: &str) -> Option<Principal> {
        let clients = model.dimension(CLIENTS).ok()?;
        let ch = clients.default_hierarchy()?;
        let uid = clients.lookup_in(ch, user).ok()?;
        let name = clients.element_name(uid).to_string();
        let mut groups = Vec::new();
        if let (Ok(cube), Ok(gdim)) = (model.cube(CLIENT_GROUPS), model.dimension(GROUPS)) {
            // Only the user's stored memberships (models can have thousands of
            // groups), in group order.
            let mut ids = Vec::new();
            cube.with_store(|store| {
                store.for_each_text(|k, v| {
                    if k[0] == uid && !v.trim().is_empty() {
                        ids.push(k[1]);
                    }
                });
            });
            if let Some(gh) = gdim.default_hierarchy() {
                ids.sort_by_key(|g| gh.index_of(*g).unwrap_or(usize::MAX));
            }
            groups.extend(
                ids.into_iter().filter(|g| gdim.element(*g).is_some()).map(|g| gdim.element_name(g).to_string()),
            );
        }
        let admin = groups.iter().any(|g| g.eq_ignore_ascii_case(ADMIN));
        Some(Principal::new(name, groups, admin))
    }

    pub fn in_group(&self, group: &str) -> bool {
        self.groups.iter().any(|g| g.eq_ignore_ascii_case(group))
    }

    /// May change the model (dimensions, cubes, rules, views...).
    pub fn can_change_model(&self) -> bool {
        self.admin || self.in_group(DATA_ADMIN)
    }

    /// May manage users, groups and security cubes.
    pub fn can_manage_security(&self) -> bool {
        self.admin || self.in_group(SECURITY_ADMIN)
    }

    /// May run the server: see and cancel everyone's threads and sessions,
    /// read the logs, set the loggers and the configuration that can change.
    pub fn can_operate(&self) -> bool {
        self.admin || self.in_group(OPERATIONS_ADMIN)
    }

    /// Whether a capability (`}Capabilities`, permission `EXECUTE`) is the
    /// user's: a group's `GRANT` gives it, else a group's `DENY` takes it
    /// away; with neither (or no `}Capabilities` cube) it is granted.
    pub fn capability(&self, model: &Model, feature: &str) -> bool {
        if self.admin {
            return true;
        }
        let Ok(cube) = model.cube(CAPABILITIES) else { return true };
        let id = |d: &str, n: &str| {
            model.dimension(d).ok().and_then(|d| d.default_hierarchy().and_then(|h| d.lookup_in(h, n).ok()))
        };
        let (Some(f), Some(p)) = (id(FEATURES, feature), id(PERMISSIONS, "EXECUTE")) else { return true };
        let mut denied = false;
        for &gid in self.group_ids(model).iter() {
            if let Ok(CellValue::String(v)) = model.read_cell(cube, &[f, p, gid]) {
                match v.trim().to_ascii_uppercase().as_str() {
                    "GRANT" => return true,
                    "DENY" => denied = true,
                    _ => {}
                }
            }
        }
        !denied
    }

    /// The user's groups as elements of `}Groups`, looked up once.
    fn group_ids(&self, model: &Model) -> std::sync::Arc<[ElementId]> {
        let Ok(gdim) = model.dimension(GROUPS) else { return std::sync::Arc::from([]) };
        let at = std::sync::Arc::as_ptr(gdim) as usize;
        if let Some((d, ids)) = &*self.group_ids.borrow() {
            if *d == at {
                return ids.clone();
            }
        }
        let ids: std::sync::Arc<[ElementId]> = match gdim.default_hierarchy() {
            Some(gh) => self.groups.iter().filter_map(|g| gdim.lookup_in(gh, g).ok()).collect(),
            None => std::sync::Arc::from([]),
        };
        *self.group_ids.borrow_mut() = Some((at, ids.clone()));
        ids
    }

    /// Highest right of the user's groups in a security cube cell row,
    /// read group by group until one gives `enough` (`Level::Admin`: the
    /// exact level).
    fn level_in(&self, model: &Model, cube: &Cube, object: ElementId, enough: Level) -> Level {
        let mut best = Level::None;
        for &gid in self.group_ids(model).iter() {
            if let Ok(CellValue::String(v)) = model.read_cell(cube, &[object, gid]) {
                best = best.max(Level::parse(&v));
                if best >= enough {
                    break;
                }
            }
        }
        best
    }

    /// Rights on a cube.
    pub fn cube_level(&self, model: &Model, cube: &str) -> Level {
        if self.admin {
            return Level::Admin;
        }
        if let Some(l) = self.cubes.borrow().get(&NameKey::new(cube)) {
            return *l;
        }
        // The cubes that say who is in which group and who may do what are
        // security administrators' whatever else says (security L1).
        let level = if is_security_cube(cube) && !self.can_manage_security() {
            Level::None
        } else {
            match (model.cube(CUBE_SECURITY), model.dimension(CUBES)) {
                (Ok(sec), Ok(cubes)) => match cubes.default_hierarchy().and_then(|h| cubes.lookup_in(h, cube).ok()) {
                    Some(id) => self.level_in(model, sec, id, Level::Admin),
                    // Control cubes are not listed in }Cubes: readable.
                    None if cube.starts_with('}') => Level::Read,
                    None => Level::None,
                },
                _ => Level::Write,
            }
        };
        self.cubes.borrow_mut().insert(NameKey::new(cube), level);
        level
    }

    /// Rights on a process: `READ` in `}ProcessSecurity` for one of the
    /// user's groups lets it be seen and run. Without that cube, only
    /// administrators see processes (as in the reference server).
    pub fn process_level(&self, model: &Model, process: &str) -> Level {
        self.listed_level(model, PROCESS_SECURITY, PROCESSES, process)
    }

    /// Cell security on a cell: the most permissive level the user's groups
    /// have in `}CellSecurity_<cube>` (whose dimensions are some of the
    /// cube's, then `}Groups`), or `None` when no group has one (no
    /// restriction). Entries apply to exactly their cells (an entry on a
    /// consolidation does not reach its children).
    pub fn cell_level(&self, model: &Model, cube: &Cube, coords: &[ElementId]) -> Option<Level> {
        self.cell_security(model, cube)?.level(coords)
    }

    /// Cell security on a cube for this user, worked out once for many
    /// cells (see `cell_level`): `None` when it restricts no cell (an
    /// administrator, a control cube, no `}CellSecurity_<cube>`). Asked per
    /// cell, the security cube's name was put together and looked up, its
    /// dimensions matched to the cube's by name and the groups looked up,
    /// for every cell: 90 ms for a million cells without a security cube,
    /// 0.5 s with one.
    ///
    /// What it learns is kept with the principal when it is dropped, for
    /// the next asker of the request.
    pub fn cell_security<'m>(&'m self, model: &'m Model, cube: &Cube) -> Option<CellSecurity<'m>> {
        if self.admin || cube.name().starts_with('}') {
            return None;
        }
        let sec = model.cube(&format!("{CELL_SECURITY_PREFIX}{}", cube.name())).ok()?.clone();
        let sdims = sec.dimensions();
        let (last, picked) = sdims.split_last()?;
        if NameKey::new(last) != NameKey::new(GROUPS) {
            return None;
        }
        let positions = picked
            .iter()
            .map(|d| cube.dimensions().iter().position(|cd| NameKey::new(cd) == NameKey::new(d)))
            .collect::<Option<Vec<usize>>>()?;
        // (The user's groups as elements: looked up once a request.)
        let groups = self.group_ids(model);
        let version = sec.read_version();
        let kept = {
            let mut all = self.cell_rights.borrow_mut();
            all.iter()
                .position(|(k, r)| std::sync::Arc::ptr_eq(k, &sec) && r.version == version)
                .map(|i| all.swap_remove(i).1)
        };
        let rights = kept.unwrap_or_else(|| {
            let stored = !model.calculates(&sec);
            Box::new(CellRights {
                version,
                stored,
                table: if stored { shared_table(&sec, version, &groups) } else { None },
                asked: 0,
                seen: Default::default(),
                last: None,
                key: Vec::new(),
            })
        });
        Some(CellSecurity { principal: self, model, sec, positions, groups, rights: RefCell::new(Some(rights)) })
    }

    /// Whether a security overlay locks a cell against this user's writes:
    /// a non-zero value in `}SecurityOverlayGlobal_<cube>` at exactly that
    /// cell (its dimensions are some of the cube's, then `}SecurityOverlay`).
    /// Administrators are not held back (as on the reference server).
    pub fn overlay_locked(&self, model: &Model, cube: &Cube, coords: &[ElementId]) -> bool {
        self.overlay(model, cube).is_some_and(|o| o.locked(coords))
    }

    /// The security overlay of a cube for this user, resolved once for many
    /// cells (see `overlay_locked`): `None` when it locks nothing (no
    /// overlay cube, or an administrator).
    pub fn overlay<'m>(&self, model: &'m Model, cube: &Cube) -> Option<Overlay<'m>> {
        if self.admin {
            return None;
        }
        let ov = model.cube(&format!("{OVERLAY_PREFIX}{}", cube.name())).ok()?;
        let (last, picked) = ov.dimensions().split_last()?;
        let odim = model.dimension(last).ok()?;
        let data = odim.default_hierarchy().and_then(|h| odim.lookup_in(h, OVERLAY_ELEMENT).ok())?;
        let positions = picked
            .iter()
            .map(|d| cube.dimensions().iter().position(|cd| NameKey::new(cd) == NameKey::new(d)))
            .collect::<Option<Vec<usize>>>()?;
        Some(Overlay { model, cube: ov, positions, data })
    }

    /// Rights on a chore (`}ChoreSecurity`, like processes).
    pub fn chore_level(&self, model: &Model, chore: &str) -> Level {
        self.listed_level(model, CHORE_SECURITY, CHORES, chore)
    }

    /// Rights on an object listed in a control dimension and governed by a
    /// security cube that, while missing, grants nothing.
    fn listed_level(&self, model: &Model, security: &str, list: &str, object: &str) -> Level {
        if self.admin {
            return Level::Admin;
        }
        match (model.cube(security), model.dimension(list)) {
            (Ok(sec), Ok(dim)) => match dim.default_hierarchy().and_then(|h| dim.lookup_in(h, object).ok()) {
                Some(id) => self.level_in(model, sec, id, Level::Admin),
                None => Level::None,
            },
            _ => Level::None,
        }
    }

    /// Rights on a dimension.
    pub fn dimension_level(&self, model: &Model, dim: &str) -> Level {
        if self.admin {
            return Level::Admin;
        }
        if let Some(l) = crate::name::with_key(dim, |k| self.dimensions.borrow().get(k).copied()) {
            return l;
        }
        let level = match (model.cube(DIMENSION_SECURITY), model.dimension(DIMENSIONS)) {
            (Ok(sec), Ok(dims)) => match dims.default_hierarchy().and_then(|h| dims.lookup_in(h, dim).ok()) {
                Some(id) => self.level_in(model, sec, id, Level::Admin),
                None if dim.starts_with('}') => Level::Read,
                None => Level::None,
            },
            _ => Level::Write,
        };
        self.dimensions.borrow_mut().insert(NameKey::new(dim), level);
        level
    }

    /// Rights on an element of a dimension (shared by its hierarchies).
    pub fn element_level(&self, model: &Model, dim: &str, element: ElementId) -> Level {
        self.element_rights(model, dim, element, Level::Admin)
    }

    /// Whether the user has at least `need` on an element: the groups are
    /// read only until one gives it.
    pub fn element_allows(&self, model: &Model, dim: &str, element: ElementId, need: Level) -> bool {
        self.element_rights(model, dim, element, need) >= need
    }

    /// An element's level, exact or (when `enough` is lower than
    /// `Level::Admin`) at least `enough` when the user has that much.
    fn element_rights(&self, model: &Model, dim: &str, element: ElementId, enough: Level) -> Level {
        if self.admin {
            return Level::Admin;
        }
        let mut all = self.elements.borrow_mut();
        let rights = match crate::name::with_key(dim, |k| all.contains_key(k)) {
            true => crate::name::with_key(dim, |k| all.get_mut(k).expect("present")),
            false => {
                let cube = model.cube(&format!("{ELEMENT_SECURITY_PREFIX}{dim}")).ok().cloned();
                all.entry(NameKey::new(dim)).or_insert(ElementRights { cube, ..Default::default() })
            }
        };
        let Some(cube) = rights.cube.clone() else { return Level::Write };
        if let Some(table) = &rights.table {
            return table.get(&element).copied().unwrap_or(Level::None);
        }
        match rights.known.get(&element) {
            Some((l, true)) => return *l,
            Some((l, false)) if *l >= enough => return *l,
            _ => {}
        }
        rights.asked += 1;
        let read = rights.asked.saturating_mul(self.groups.len().max(1));
        let elements = model.dimension(dim).map_or(usize::MAX, |d| d.id_capacity());
        if rights.asked > ELEMENT_SCAN_AFTER && read.saturating_mul(8) >= elements && model.calculates(&cube) {
            // Rights given by rules: every element's, read in batches a group
            // at a time (an element out once a group gives it ADMIN).
            if let Some(table) = rule_rights(model, &cube, &self.group_ids(model)) {
                let level = table.get(&element).copied().unwrap_or(Level::None);
                rights.table = Some(table);
                rights.known = Default::default();
                return level;
            }
        }
        if rights.asked > ELEMENT_SCAN_AFTER
            && read.saturating_mul(8) >= cube.stored_cells().1
            && !model.calculates(&cube)
        {
            // Many elements asked about: every element's level from one
            // pass over the stored rights (only the user's groups count).
            let groups: rustc_hash::FxHashSet<ElementId> = self.group_ids(model).iter().copied().collect();
            let mut table: rustc_hash::FxHashMap<ElementId, Level> = rustc_hash::FxHashMap::default();
            cube.with_store(|store| {
                store.for_each_text(|k, v| {
                    if k.len() == 2 && groups.contains(&k[1]) {
                        let l = Level::parse(v);
                        let e = table.entry(k[0]).or_insert(Level::None);
                        *e = (*e).max(l);
                    }
                });
            });
            let level = table.get(&element).copied().unwrap_or(Level::None);
            rights.table = Some(table);
            rights.known = Default::default();
            return level;
        }
        let level = self.level_in(model, &cube, element, enough);
        rights.known.insert(element, (level, enough == Level::Admin || level < enough));
        level
    }
}

/// Every element's level in an element security cube whose rights rules
/// give, for some groups: the groups no statement names from the stored
/// rights in one pass, the others read in batches, a group at a time.
fn rule_rights(model: &Model, cube: &Cube, groups: &[ElementId]) -> Option<rustc_hash::FxHashMap<ElementId, Level>> {
    let dims = model.cube_dims(cube).ok()?;
    let d = dims.first()?;
    let ruled: Option<Vec<ElementId>> =
        model.compiled_rules(cube).and_then(|c| c.as_ref().as_ref().ok().and_then(|c| c.area_elements(1)));
    let (calculated, stored): (Vec<ElementId>, Vec<ElementId>) = match &ruled {
        Some(named) => groups.iter().partition(|g| named.binary_search(g).is_ok()),
        None => (groups.to_vec(), Vec::new()),
    };
    let mut table: rustc_hash::FxHashMap<ElementId, Level> = rustc_hash::FxHashMap::default();
    if !stored.is_empty() {
        let stored: rustc_hash::FxHashSet<ElementId> = stored.into_iter().collect();
        cube.with_store(|store| {
            store.for_each_text(|k, v| {
                if k.len() == 2 && stored.contains(&k[1]) {
                    let at = table.entry(k[0]).or_insert(Level::None);
                    *at = (*at).max(Level::parse(v));
                }
            });
        });
    }
    let mut open: Vec<ElementId> = (0..d.id_capacity() as ElementId)
        .filter(|e| d.element(*e).is_some() && table.get(e).is_none_or(|l| *l < Level::Admin))
        .collect();
    for &g in &calculated {
        for part in open.chunks(1 << 16) {
            let keys: Vec<[ElementId; 2]> = part.iter().map(|e| [*e, g]).collect();
            let refs: Vec<&[ElementId]> = keys.iter().map(|k| k.as_slice()).collect();
            let values = model.read_many(cube, &refs).ok()?;
            for (e, v) in part.iter().zip(values) {
                if let CellValue::String(v) = v {
                    let l = Level::parse(&v);
                    let at = table.entry(*e).or_insert(Level::None);
                    *at = (*at).max(l);
                }
            }
        }
        open.retain(|e| table.get(e).is_none_or(|l| *l < Level::Admin));
        if open.is_empty() {
            break;
        }
    }
    Some(table)
}

/// What is known of one user's rights in one cell security cube.
#[derive(Debug)]
struct CellRights {
    /// The security cube's version this was read at.
    version: u64,
    /// The security cube has no rules: its rights are its stored cells.
    stored: bool,
    /// Every entry of the user's groups, from one pass over the stored
    /// rights (once many cells are asked about; shared between requests).
    table: Option<std::sync::Arc<RightsTable>>,
    /// Cells asked about one by one so far.
    asked: usize,
    /// Levels read cell by cell: the level, and whether it is exact (a
    /// check stops at the first group that gives what it needs: then the
    /// level is only known to be at least that).
    seen: rustc_hash::FxHashMap<Box<[ElementId]>, (Option<Level>, bool)>,
    /// The entry asked about last and its level (exact): the cells of a
    /// grid come a row at a time, and a row is often one entry.
    last: Option<(Box<[ElementId]>, Option<Level>)>,
    /// The entry being asked about (kept for its allocation).
    key: Vec<ElementId>,
}

/// The entries of some groups in a cell security cube without rules: the
/// most permissive level at each combination of elements that has one.
#[derive(Debug, Default)]
pub struct RightsTable {
    levels: rustc_hash::FxHashMap<Box<[ElementId]>, Level>,
    /// Per dimension of the security cube (but `}Groups`), the elements
    /// some entry is at, as bits by element id: a cell with an element at
    /// none has no entry, which is most cells of most cubes.
    present: Vec<Vec<u64>>,
    /// The lowest level any entry gives.
    lowest: Option<Level>,
}

impl RightsTable {
    fn read(sec: &Cube, groups: &[ElementId]) -> RightsTable {
        let picked = sec.dimensions().len().saturating_sub(1);
        let mut table = RightsTable { present: vec![Vec::new(); picked], ..Default::default() };
        sec.with_store(|store| {
            store.for_each_text(|k, v| {
                if k.len() != picked + 1 || !groups.contains(&k[picked]) || v.trim().is_empty() {
                    return;
                }
                let level = Level::parse(v);
                match table.levels.get_mut(&k[..picked]) {
                    Some(at) => *at = (*at).max(level),
                    None => {
                        table.levels.insert(k[..picked].into(), level);
                    }
                }
            });
        });
        for (key, level) in &table.levels {
            table.lowest = Some(table.lowest.map_or(*level, |l| l.min(*level)));
            for (bits, &e) in table.present.iter_mut().zip(key.iter()) {
                let (word, bit) = (e as usize / 64, e as usize % 64);
                if bits.len() <= word {
                    bits.resize(word + 1, 0);
                }
                bits[word] |= 1 << bit;
            }
        }
        table
    }

    /// Whether the cell at `coords` may have an entry: an entry is at each
    /// of its elements at the security cube's dimensions (`positions`).
    #[inline]
    fn may_hold(&self, positions: &[usize], coords: &[ElementId]) -> bool {
        self.present.iter().zip(positions).all(|(bits, p)| {
            coords
                .get(*p)
                .is_some_and(|e| bits.get(*e as usize / 64).is_some_and(|w| w & (1 << (*e as usize % 64)) != 0))
        })
    }

    /// The level at an entry (`None`: there is none).
    #[inline]
    fn level(&self, key: &[ElementId]) -> Option<Level> {
        self.levels.get(key).copied()
    }
}

/// Tables read lately, for the requests that come next (most requests of a
/// user ask about the same security cube, unchanged): by the security
/// cube (held weakly: its address is its own while it is kept here), its
/// version and the groups.
type SharedTables = Vec<(std::sync::Weak<Cube>, u64, std::sync::Arc<[ElementId]>, std::sync::Arc<RightsTable>)>;
static TABLES: parking_lot::Mutex<SharedTables> = parking_lot::Mutex::new(Vec::new());

/// The most tables kept, and the most entries of a table that is.
const TABLES_KEPT: usize = 32;
const TABLE_ENTRIES_KEPT: usize = 1 << 20;

fn shared_table(sec: &std::sync::Arc<Cube>, version: u64, groups: &[ElementId]) -> Option<std::sync::Arc<RightsTable>> {
    let at = std::sync::Arc::as_ptr(sec);
    let tables = TABLES.lock();
    tables.iter().find(|(k, v, g, _)| k.as_ptr() == at && *v == version && **g == *groups).map(|t| t.3.clone())
}

fn share_table(
    sec: &std::sync::Arc<Cube>,
    version: u64,
    groups: &std::sync::Arc<[ElementId]>,
    table: &std::sync::Arc<RightsTable>,
) {
    // (A private copy's rights, a transaction's or a sandbox's, are its
    // own: nobody else asks about them.)
    if table.levels.len() > TABLE_ENTRIES_KEPT || sec.read_version() != sec.data_version() {
        return;
    }
    let at = std::sync::Arc::as_ptr(sec);
    let mut tables = TABLES.lock();
    // (Another version of the cube replaces what is kept of it; what is
    // kept of a cube that is gone goes.)
    tables.retain(|(k, v, g, _)| k.strong_count() > 0 && !(k.as_ptr() == at && (*v != version || **g == **groups)));
    if tables.len() >= TABLES_KEPT {
        tables.remove(0);
    }
    tables.push((std::sync::Arc::downgrade(sec), version, groups.clone(), table.clone()));
}

/// Cells asked about one by one before the security cube's stored rights
/// may be read in one pass instead: once the cells read so far come to an
/// eighth of the rights stored.
const CELL_SCAN_AFTER: usize = 64;

/// A security cube of at most this many stored rights is read in one pass
/// when first asked whether it hides anything (it usually hides nothing
/// from the user, and a query then reads its cells as an administrator's).
const CELL_SCAN_AT_ONCE: usize = 1 << 16;

/// A user's cell security on one cube, resolved once (see
/// `Principal::cell_security`). The level of a cell depends on its
/// elements at the security cube's dimensions only: it is worked out once
/// per combination of those.
pub struct CellSecurity<'m> {
    principal: &'m Principal,
    model: &'m Model,
    sec: std::sync::Arc<Cube>,
    /// The cube's positions of the security cube's dimensions but the last.
    positions: Vec<usize>,
    /// The user's groups, as elements of `}Groups`.
    groups: std::sync::Arc<[ElementId]>,
    /// (Always there until dropped.)
    rights: RefCell<Option<Box<CellRights>>>,
}

impl Drop for CellSecurity<'_> {
    fn drop(&mut self) {
        // What was learnt, for the request's next asker.
        let Some(rights) = self.rights.get_mut().take() else { return };
        if let Ok(mut all) = self.principal.cell_rights.try_borrow_mut() {
            all.retain(|(k, _)| !std::sync::Arc::ptr_eq(k, &self.sec));
            all.push((self.sec.clone(), rights));
        }
    }
}

impl CellSecurity<'_> {
    /// The most permissive level the user's groups have at a cell, or
    /// `None` when no group has one (no restriction).
    pub fn level(&self, coords: &[ElementId]) -> Option<Level> {
        self.ask(coords, Level::Admin)
    }

    /// Whether the user's groups give `need` at a cell, or nothing at all
    /// (no restriction). Read group by group until one gives that much: a
    /// user of many groups is usually let through by the first.
    pub fn allows(&self, coords: &[ElementId], need: Level) -> bool {
        self.ask(coords, need).is_none_or(|l| l >= need)
    }

    /// Whether any cell may be below `need` for the user. Where the stored
    /// rights are few they are read to tell (see `CELL_SCAN_AT_ONCE`).
    pub fn restricts(&self, need: Level) -> bool {
        let mut slot = self.rights.borrow_mut();
        let rights = slot.as_mut().expect("rights");
        if rights.table.is_none() && rights.stored && self.sec.stored_cells().1 <= CELL_SCAN_AT_ONCE {
            self.read_table(rights);
        }
        match &rights.table {
            Some(table) => table.lowest.is_some_and(|l| l < need),
            None => true,
        }
    }

    fn read_table(&self, rights: &mut CellRights) {
        let table = std::sync::Arc::new(RightsTable::read(&self.sec, &self.groups));
        share_table(&self.sec, rights.version, &self.groups, &table);
        rights.table = Some(table);
        rights.seen = Default::default();
        rights.last = None;
    }

    /// The level at a cell: exact, or (when `enough` is lower than
    /// `Level::Admin`) at least `enough` when the user has that much.
    fn ask(&self, coords: &[ElementId], enough: Level) -> Option<Level> {
        let mut slot = self.rights.borrow_mut();
        let rights = &mut **slot.as_mut().expect("rights");
        // (Most cells of most cubes have no entry: told from the cell's
        // elements alone, before anything is put together.)
        if rights.table.as_ref().is_some_and(|t| !t.may_hold(&self.positions, coords)) {
            return None;
        }
        let mut key = std::mem::take(&mut rights.key);
        key.clear();
        for p in &self.positions {
            match coords.get(*p) {
                Some(e) => key.push(*e),
                None => {
                    rights.key = key;
                    return None;
                }
            }
        }
        let level = self.ask_key(rights, &mut key, enough);
        rights.key = key;
        level
    }

    fn ask_key(&self, rights: &mut CellRights, key: &mut Vec<ElementId>, enough: Level) -> Option<Level> {
        if let Some(table) = &rights.table {
            return table.level(key);
        }
        if let Some((last, level)) = &rights.last {
            if **last == **key {
                return *level;
            }
        }
        match rights.seen.get(key.as_slice()) {
            Some((l, true)) => return *l,
            Some((Some(l), false)) if *l >= enough => return Some(*l),
            _ => {}
        }
        rights.asked += 1;
        // Many cells asked about: every entry of the user's groups from one
        // pass over the stored rights.
        if rights.stored
            && rights.asked > CELL_SCAN_AFTER
            && rights.asked.saturating_mul(self.groups.len().max(1)).saturating_mul(8) >= self.sec.stored_cells().1
        {
            self.read_table(rights);
            return rights.table.as_ref().and_then(|t| t.level(key));
        }
        let picked = key.len();
        let mut best: Option<Level> = None;
        let mut exact = true;
        key.push(0);
        for (i, g) in self.groups.iter().enumerate() {
            key[picked] = *g;
            if let Ok(CellValue::String(v)) = self.model.read_cell(&self.sec, key) {
                if !v.trim().is_empty() {
                    let l = Level::parse(&v);
                    best = Some(best.map_or(l, |b| b.max(l)));
                    // (Nothing gives more, or nothing more is asked.)
                    if l >= enough {
                        exact = l == Level::Admin || i + 1 == self.groups.len();
                        break;
                    }
                }
            }
        }
        key.truncate(picked);
        rights.seen.insert(key.as_slice().into(), (best, exact));
        if exact {
            rights.last = Some((key.as_slice().into(), best));
        }
        best
    }
}

/// A cube's security overlay, resolved once (see `Principal::overlay`).
pub struct Overlay<'m> {
    model: &'m Model,
    cube: &'m std::sync::Arc<Cube>,
    positions: Vec<usize>,
    data: ElementId,
}

impl Overlay<'_> {
    /// Whether the overlay locks a cell (a non-zero value at exactly it).
    pub fn locked(&self, coords: &[ElementId]) -> bool {
        let mut key: Vec<ElementId> = Vec::with_capacity(self.positions.len() + 1);
        for p in &self.positions {
            let Some(e) = coords.get(*p) else { return false };
            key.push(*e);
        }
        key.push(self.data);
        match self.model.read_cell(self.cube, &key) {
            Ok(CellValue::Number(n)) => n != 0.0,
            Ok(CellValue::String(s)) => !s.trim().is_empty() && s.trim() != "0",
            Err(_) => false,
        }
    }
}

/// MDX member filter enforcing element security.
pub struct ElementFilter<'a> {
    model: &'a Model,
    principal: &'a Principal,
    /// The user's cell security per cube asked about (by the cube's
    /// address), worked out once.
    cells: RefCell<Vec<(usize, Option<CellSecurity<'a>>)>>,
    /// Whether cells of a cube asked about may be hidden (by its address).
    hides: RefCell<Vec<(usize, bool)>>,
    /// The thread the filter was made on (see `this_thread`), checked on
    /// every call.
    owner: usize,
}

/// What tells the running thread from every other that is alive: where
/// its own copy of a thread-local lies (a load; the thread's id is a
/// shared count taken and given back).
#[inline]
fn this_thread() -> usize {
    thread_local! {
        static HERE: u8 = const { 0 };
    }
    HERE.with(|here| std::ptr::from_ref(here) as usize)
}

impl<'a> ElementFilter<'a> {
    pub fn new(model: &'a Model, principal: &'a Principal) -> Self {
        ElementFilter {
            model,
            principal,
            cells: RefCell::new(Vec::new()),
            hides: RefCell::new(Vec::new()),
            owner: this_thread(),
        }
    }

    /// Asks the user's cell security on `cube` (`None`: no cell is restricted).
    fn cell_security<R>(&self, cube: &Cube, ask: impl FnOnce(Option<&CellSecurity<'a>>) -> R) -> R {
        self.on_its_thread_when_asked();
        let key = std::ptr::from_ref(cube) as usize;
        let mut cells = self.cells.borrow_mut();
        let at = match cells.iter().position(|(k, _)| *k == key) {
            Some(at) => at,
            None => {
                self.on_its_thread();
                cells.push((key, self.principal.cell_security(self.model, cube)));
                cells.len() - 1
            }
        };
        ask(cells[at].1.as_ref())
    }

    /// The principal's caches are not synchronized: the filter may only be
    /// asked on the thread it was made on (see the `Sync` below).
    /// (In every build, wherever the filter fills what it keeps: asked
    /// elsewhere, that would be written by two threads at once with
    /// nothing to say so. Security audit I1.)
    ///
    /// The questions asked for every cell of a secured grid check in debug
    /// builds only (`on_its_thread_when_asked`): checked in every build, a
    /// grid of a million secured cells took a tenth longer.
    #[inline]
    fn on_its_thread(&self) {
        assert!(this_thread() == self.owner, "the member filter was asked on another thread than its request's");
    }
}

// SAFETY: the evaluator must be `Sync` to hand its grids to worker threads,
// and it holds the filter; but only the request's own thread resolves sets
// and members (the workers compute cells), so the principal's per-request
// caches (`RefCell`s) are only ever touched by that one thread. Debug
// builds check this on every call; every build checks it where the filter
// writes what it keeps about a cube (`on_its_thread`): another thread
// asking about a cube first ends in a panic, not in a race.
/// See `ElementFilter::on_its_thread`.
impl ElementFilter<'_> {
    #[inline]
    fn on_its_thread_when_asked(&self) {
        #[cfg(debug_assertions)]
        self.on_its_thread();
    }
}

unsafe impl Sync for ElementFilter<'_> {}
unsafe impl Send for ElementFilter<'_> {}

impl crate::mdx::MemberFilter for ElementFilter<'_> {
    fn user(&self) -> &str {
        &self.principal.user
    }

    fn visible(&self, dimension: &str, _hierarchy: &str, element: ElementId) -> bool {
        self.on_its_thread_when_asked();
        self.principal.element_allows(self.model, dimension, element, Level::Read)
    }

    fn private_subset(&self, dimension: &str, hierarchy: &str, name: &str) -> Option<crate::dimension::Subset> {
        self.on_its_thread();
        self.model.private_subset(&self.principal.user, dimension, hierarchy, name).cloned()
    }

    fn restricts_elements(&self) -> bool {
        !self.principal.admin
    }

    fn restricts_dimension(&self, dimension: &str) -> bool {
        !self.principal.admin && self.model.cube(&format!("{ELEMENT_SECURITY_PREFIX}{dimension}")).is_ok()
    }

    fn cube_readable(&self, cube: &Cube) -> bool {
        self.on_its_thread_when_asked();
        self.principal.cube_level(self.model, cube.name()).can_read()
    }

    fn hides_cells(&self, cube: &Cube) -> bool {
        self.on_its_thread_when_asked();
        let key = std::ptr::from_ref(cube) as usize;
        if let Some((_, hides)) = self.hides.borrow().iter().find(|(k, _)| *k == key) {
            return *hides;
        }
        self.on_its_thread();
        // (A security cube that gives the user's groups READ or more
        // wherever it gives them anything hides nothing.)
        let hides = self.cell_security(cube, |s| s.is_some_and(|s| s.restricts(Level::Read)));
        self.hides.borrow_mut().push((key, hides));
        hides
    }

    fn cell_hidden(&self, cube: &Cube, coords: &[ElementId]) -> bool {
        self.cell_security(cube, |s| s.is_some_and(|s| !s.allows(coords, Level::Read)))
    }
}

/// The passwords tried first by anyone guessing one: the heads of the
/// lists of passwords found in breaches, and the ones products ship with.
/// Sorted, in lower case.
const COMMON_PASSWORDS: &[&str] = &[
    "000000",
    "111111",
    "11111111",
    "112233",
    "121212",
    "123123",
    "123321",
    "1234",
    "12345",
    "123456",
    "1234567",
    "12345678",
    "123456789",
    "1234567890",
    "12345678910",
    "123456789a",
    "123456a",
    "123qwe",
    "131313",
    "159753",
    "1q2w3e",
    "1q2w3e4r",
    "1q2w3e4r5t",
    "1qaz2wsx",
    "555555",
    "654321",
    "666666",
    "696969",
    "777777",
    "7777777",
    "888888",
    "987654321",
    "a123456",
    "aaaaaa",
    "abc123",
    "abcd1234",
    "access",
    "admin",
    "admin1",
    "admin123",
    "administrator",
    "amanda",
    "andrew",
    "apple",
    "asdfgh",
    "asdfghjkl",
    "ashley",
    "austin",
    "baseball",
    "batman",
    "biteme",
    "buster",
    "changeme",
    "charlie",
    "cheese",
    "chelsea",
    "computer",
    "dallas",
    "daniel",
    "default",
    "dragon",
    "flower",
    "football",
    "freedom",
    "george",
    "ginger",
    "guest",
    "harley",
    "hello",
    "hello123",
    "hockey",
    "hunter",
    "iloveyou",
    "jennifer",
    "jessica",
    "jordan",
    "joshua",
    "killer",
    "letmein",
    "login",
    "love",
    "maggie",
    "master",
    "matrix",
    "matthew",
    "michael",
    "michelle",
    "monkey",
    "mustang",
    "nicole",
    "p@ssw0rd",
    "p@ssword",
    "pass",
    "pass123",
    "passw0rd",
    "password",
    "password!",
    "password1",
    "password12",
    "password123",
    "pepper",
    "princess",
    "q1w2e3r4",
    "qazwsx",
    "qwe123",
    "qwerty",
    "qwerty1",
    "qwerty123",
    "qwertyuiop",
    "ranger",
    "robert",
    "root",
    "secret",
    "shadow",
    "soccer",
    "starwars",
    "summer",
    "sunshine",
    "superman",
    "taylor",
    "test",
    "test123",
    "thomas",
    "thunder",
    "tigger",
    "toor",
    "trustno1",
    "welcome",
    "welcome1",
    "welcome123",
    "yankees",
    "zaq12wsx",
    "zxcvbn",
    "zxcvbnm",
];

/// Whether a password is one of those tried first by anyone guessing
/// (`Security.PasswordDenyCommon`): in any case of letters, and with
/// nothing around it.
pub fn common_password(password: &str) -> bool {
    let lower = password.trim().to_lowercase();
    COMMON_PASSWORDS.binary_search(&lower.as_str()).is_ok()
}

#[cfg(test)]
mod common_password_tests {
    use super::*;

    #[test]
    fn the_list_is_searched_as_it_is_sorted() {
        assert!(COMMON_PASSWORDS.windows(2).all(|w| w[0] < w[1]), "sorted, none twice");
        for known in ["password", "PASSWORD", " Qwerty123 ", "123456", "zxcvbnm", "000000"] {
            assert!(common_password(known), "{known}");
        }
        for other in ["", "correct horse battery staple", "password-of-my-own", "12345678901"] {
            assert!(!common_password(other), "{other}");
        }
    }
}
