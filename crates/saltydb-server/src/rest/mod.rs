//! OData v4 REST resources for one database, compatible with the reference server.
//!
//! Only resources for features that are actually implemented are exposed:
//! Dimensions, Hierarchies, Elements, Edges, ElementAttributes, Cubes and
//! cell updates. Everything is driven by a small entity graph ([`Node`]),
//! so path navigation, `$expand`, `$select` and `$filter` work uniformly at
//! any depth. Payload shapes, context URLs and error codes follow what a
//! real reference server returns (verified with the reference probe).
//!
//! `dispatch` is a pure function of the request so it can be reused by
//! `$batch` and asynchronous (`Prefer: respond-async`) execution.

use std::sync::Arc;

use saltydb_core::dimension::Edge;
use saltydb_core::error::sentence;
use saltydb_core::{
    AttrValue, AttributeKind, CellValue, Cube, Database, Dimension, ElementId, ElementType, Error, Model, NameKey, Op,
};
use serde_json::{json, Map, Value};

use crate::cellset::Cellset;
use crate::filter::{self, Target};
use crate::odata::{parse_path, Key, QueryOptions, Segment};
use saltydb_core::mdx::{AxisMember, AxisResult, Evaluator};

mod actions;
mod cells;
mod graph;
mod render;
mod writes;
pub(crate) use actions::*;
pub(crate) use cells::*;
pub(crate) use graph::*;
pub(crate) use render::*;
use writes::*;
pub(crate) use writes::{bind_path, refuse_signs};

#[derive(Clone)]
pub enum Body {
    Json(Value),
    Text(String),
    Xml(String),
    /// A document's bytes (`application/octet-stream`).
    Bytes(Vec<u8>),
    Empty,
    /// JSON written as it is produced (large cellsets): sent in chunks, never
    /// held whole in memory.
    Stream(Arc<dyn Fn(&mut dyn std::io::Write) -> std::io::Result<()> + Send + Sync>),
}

impl Body {
    /// The `Content-Type` a body is sent with in a reply of `status` (as the
    /// reference server sends it).
    pub fn content_type(&self, status: u16) -> Option<&'static str> {
        match self {
            Body::Json(_) if status >= 400 => Some("application/json; charset=utf-8"),
            Body::Json(_) => Some("application/json; odata.metadata=minimal; odata.streaming=true; charset=utf-8"),
            Body::Text(_) => Some("text/plain; charset=utf-8"),
            Body::Xml(_) => Some("application/xml; charset=utf-8"),
            Body::Bytes(_) => Some("application/octet-stream"),
            Body::Stream(_) => Some("application/json; odata.metadata=minimal; odata.streaming=true; charset=utf-8"),
            Body::Empty => None,
        }
    }

    /// The body's bytes, copied.
    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            Body::Json(v) => serde_json::to_vec(v).unwrap_or_default(),
            Body::Text(t) | Body::Xml(t) => t.clone().into_bytes(),
            Body::Bytes(b) => b.clone(),
            Body::Empty => Vec::new(),
            Body::Stream(f) => {
                let mut out = Vec::new();
                let _ = f(&mut out);
                out
            }
        }
    }

    /// The body's bytes, taken: text and bytes are moved, not copied, and a
    /// JSON tree is let go once it is written.
    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            Body::Json(v) => serde_json::to_vec(&v).unwrap_or_default(),
            Body::Text(t) | Body::Xml(t) => t.into_bytes(),
            Body::Bytes(b) => b,
            Body::Empty => Vec::new(),
            Body::Stream(f) => {
                let mut out = Vec::new();
                let _ = f(&mut out);
                out
            }
        }
    }
}

#[derive(Clone)]
pub struct Reply {
    pub status: u16,
    pub body: Body,
    /// Extra response headers (`ETag`, `Location`).
    pub headers: Vec<(&'static str, String)>,
    /// Whether a node of a cluster answers the request again once its
    /// catalog has caught up with its leader's (see `dispatch`). Not sent.
    pub(crate) retry: Retry,
    /// The request was refused for the user's rights (answered `400` as
    /// the reference server answers, or `403`): written to the audit log.
    /// Not sent.
    pub(crate) denied: bool,
}

/// When a reply is answered again on a node whose catalog was behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Retry {
    /// By its status: a `404`, or a query that failed.
    ByStatus,
    /// The request was refused for what this node's model holds or lacks (a
    /// name it does not know, one it holds as taken), whatever its status.
    IfBehind,
    /// Never: code ran for it (a process, a chore), and may have committed
    /// or done what cannot be done twice before it failed.
    Never,
}

impl Reply {
    pub fn new(status: u16, body: Body) -> Reply {
        Reply { status, body, headers: Vec::new(), retry: Retry::ByStatus, denied: status == 403 }
    }

    pub fn json(status: u16, v: Value) -> Reply {
        Reply::new(status, Body::Json(v))
    }

    pub fn no_content() -> Reply {
        Reply::new(204, Body::Empty)
    }

    /// Error body: `{"error":{"code":"278","message":"..."}}`.
    pub fn error(status: u16, code: &str, message: impl Into<String>) -> Reply {
        Reply::json(status, json!({ "error": { "code": code, "message": message.into() } }))
    }

    /// The same reply, answered again where the node's catalog was behind
    /// (see `Retry::IfBehind`).
    pub(crate) fn retried_if_behind(mut self) -> Reply {
        self.retry = Retry::IfBehind;
        self
    }

    /// The same reply, never answered again (see `Retry::Never`).
    pub(crate) fn never_retried(mut self) -> Reply {
        self.retry = Retry::Never;
        self
    }

    pub(crate) fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Reply {
        self.headers.push((name, value.into()));
        self
    }

    /// The `Content-Type` this reply is sent with (as the reference server sends it).
    pub fn content_type(&self) -> Option<&'static str> {
        self.body.content_type(self.status)
    }

    /// The same reply with a streamed body produced into memory (where the
    /// body is needed as a value: batches, asynchronous results).
    pub fn materialized(self) -> Reply {
        match &self.body {
            Body::Stream(_) => {
                let bytes = self.body_bytes();
                let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                Reply { body: Body::Json(v), ..self }
            }
            _ => self,
        }
    }

    /// Serialized body bytes.
    pub fn body_bytes(&self) -> Vec<u8> {
        self.body.to_bytes()
    }
}

/// A request as the resource handlers (`chore::dispatch`, ...) take it:
/// the services, the method, the path parsed, the query options, the body
/// and the context prefix. (They took these as six to eight arguments each,
/// and a value every request carries had to be added to all of them.)
#[derive(Clone, Copy)]
pub struct Call<'a> {
    pub svc: &'a Services,
    pub method: &'a str,
    pub segs: &'a [Segment],
    pub opts: &'a QueryOptions,
    pub body: &'a [u8],
    /// See [`Request::upload`].
    pub upload: Option<&'a std::path::Path>,
    /// The context URL's prefix (`../` per segment).
    pub prefix: &'a str,
    /// `.../$count` was asked for.
    pub count_only: bool,
}

/// Shared services every request can use.
pub struct Services {
    /// Name of the database the request addresses.
    pub database: String,
    pub cellsets: Arc<crate::cellset::CellsetStore>,
    /// Resolves another hosted database (cross-database MDX).
    pub resolve: Arc<dyn Fn(&str) -> Option<Arc<Database>> + Send + Sync>,
    pub mdx: saltydb_core::mdx::MdxOptions,
    /// Cluster peers (MDX pushdown); `None` on a single node.
    pub cluster: Option<Arc<crate::cluster::Cluster>>,
    /// Who the request runs as.
    pub identity: crate::auth::Identity,
    /// Sessions of the database (`IsActive`, `ActiveSession/tm1.Close`).
    pub sessions: Option<Arc<crate::auth::Sessions>>,
    /// The request's session id, if any.
    pub session: Option<String>,
    /// Process error logs of the database.
    pub error_logs: Arc<crate::process::ErrorLogs>,
    /// Process debugging sessions of the database.
    pub debug_sessions: Arc<crate::debug::DebugSessions>,
    /// The server's running work.
    pub threads: Arc<crate::threads::Threads>,
    /// Subsets of the database's sessions.
    pub session_subsets: Arc<crate::session_subsets::SessionSubsets>,
    /// The port the server listens on, and whether it speaks HTTPS.
    pub http_port: u16,
    pub secure: bool,
    /// Most threads the reads of a batch run on (1: one after another), as
    /// the setting is now.
    pub batch_readers: Arc<std::sync::atomic::AtomicUsize>,
    /// The configuration file as the server read it at start.
    pub config: Arc<crate::config::Config>,
    /// What the request itself asks for: `Some(false)` one after another,
    /// `Some(true)` in parallel.
    pub batch_parallel: Option<bool>,
}

impl Services {
    /// What the request's session subsets are kept under: its session, or
    /// its user when it has no session.
    pub(crate) fn session_key(&self) -> String {
        self.session.clone().unwrap_or_else(|| format!("user:{}", self.identity.user.to_lowercase()))
    }
}

thread_local! {
    static PRINCIPAL: std::cell::RefCell<Option<std::rc::Rc<saltydb_core::security::Principal>>> = const { std::cell::RefCell::new(None) };
    static SESSIONS: std::cell::RefCell<Option<Arc<crate::auth::Sessions>>> = const { std::cell::RefCell::new(None) };
    static PLAIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static COMPACT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static COMPACT_WRITTEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Where the request's attributes come from, when not from their
    /// dimensions alone.
    static ATTRIBUTES: std::cell::RefCell<Option<Attributes>> = const { std::cell::RefCell::new(None) };
}

/// What attributes are rendered from beside the values written to their
/// dimensions: the cells of the request's model, for rules of attribute
/// cubes.
#[derive(Clone)]
struct Attributes {
    model: Arc<Model>,
    db: Option<Arc<Database>>,
}

impl Attributes {
    /// An element's attribute (a rule that cannot be worked out gives none).
    fn value(&self, d: &Dimension, attribute: &str, id: ElementId) -> Option<AttrValue> {
        let read = || self.model.attribute(d, attribute, id).ok().flatten().map(std::borrow::Cow::into_owned);
        match &self.db {
            Some(db) => db.routed(read),
            None => read(),
        }
    }
}

/// Whether the response being written on this thread is in the compact
/// format (values without their names).
fn compact_format() -> bool {
    COMPACT.with(|c| c.get())
}

fn with_compact<T>(compact: bool, f: impl FnOnce() -> T) -> T {
    let prev = COMPACT.with(|c| c.replace(compact));
    let out = f();
    COMPACT.with(|c| c.set(prev));
    out
}

/// Whether the response being written on this thread was asked for with
/// `odata.metadata=none`: entities then carry no `@odata.id`.
pub(crate) fn plain_metadata() -> bool {
    PLAIN.with(|p| p.get())
}

fn with_plain<T>(plain: bool, f: impl FnOnce() -> T) -> T {
    let prev = PLAIN.with(|p| p.replace(plain));
    let out = f();
    PLAIN.with(|p| p.set(prev));
    out
}

/// Runs `f` as another principal (requests that reach another database).
pub(crate) fn with_principal<T>(p: saltydb_core::security::Principal, f: impl FnOnce() -> T) -> T {
    let _scope = RequestScope::enter(
        std::rc::Rc::new(p),
        SESSIONS.with(|s| s.borrow().clone()),
        ATTRIBUTES.with(|l| l.borrow().clone()),
    );
    f()
}

/// What rendering a request reads from its thread: who asks, the database's
/// sessions, where attributes come from. Set while the request is dispatched, and again on
/// the thread a streamed body is written on (after the dispatch, elsewhere:
/// without it, security would not apply there). Put back when dropped, a
/// panic included (the thread serves other requests after).
struct RequestScope {
    prev: (
        Option<std::rc::Rc<saltydb_core::security::Principal>>,
        Option<Arc<crate::auth::Sessions>>,
        Option<Attributes>,
    ),
}

impl RequestScope {
    fn enter(
        principal: std::rc::Rc<saltydb_core::security::Principal>,
        sessions: Option<Arc<crate::auth::Sessions>>,
        attributes: Option<Attributes>,
    ) -> RequestScope {
        RequestScope {
            prev: (
                PRINCIPAL.with(|p| p.replace(Some(principal))),
                SESSIONS.with(|s| s.replace(sessions)),
                ATTRIBUTES.with(|l| l.replace(attributes)),
            ),
        }
    }
}

impl Drop for RequestScope {
    fn drop(&mut self) {
        let (principal, sessions, attributes) = std::mem::take(&mut self.prev);
        PRINCIPAL.with(|p| *p.borrow_mut() = principal);
        SESSIONS.with(|s| *s.borrow_mut() = sessions);
        ATTRIBUTES.with(|l| *l.borrow_mut() = attributes);
    }
}

/// The caller's identity in another hosted database, or the reference
/// server's "no read rights" error when the caller has no access there.
pub(crate) fn identity_in(db: &dyn Backend, svc: &Services, target: &Database) -> R<crate::auth::Identity> {
    let mode = db.database().map_or(saltydb_core::SecurityMode::None, |d| d.config().security.mode);
    let own = db.database().map(|d| d.name().to_string()).unwrap_or_default();
    crate::auth::identity_in(mode, &own, &svc.identity, target)
        .ok_or_else(|| Reply::error(400, "65", "ObjectSecurityNoReadRights"))
}

/// The caller of the request this thread serves. A thread outside any
/// request (no `RequestScope`) is nobody: no rights at all, not the system
/// (code that forgot to carry the caller across a thread ran as an
/// administrator; architecture A11). It is told once in the event log.
pub(crate) fn principal() -> std::rc::Rc<saltydb_core::security::Principal> {
    PRINCIPAL.with(|p| p.borrow().clone()).unwrap_or_else(|| {
        static TOLD: std::sync::Once = std::sync::Once::new();
        TOLD.call_once(|| tracing::warn!("security asked for outside any request: answered as nobody"));
        std::rc::Rc::new(saltydb_core::security::Principal::new(String::new(), Vec::new(), false))
    })
}

fn user_active(user: &str) -> bool {
    SESSIONS.with(|s| s.borrow().as_ref().is_some_and(|s| s.is_active(user)))
        || principal().user.eq_ignore_ascii_case(user)
}

/// Enforces object security on everything a request changes.
struct Secured<'a> {
    inner: &'a mut dyn Backend,
    principal: std::rc::Rc<saltydb_core::security::Principal>,
    /// Whether the request's user gave their credentials lately enough for
    /// the changes `Security.ReauthMinutes` guards (see `signed_in_lately`).
    fresh: bool,
}

/// Whether the request's user gave their credentials lately enough for the
/// changes and actions `Security.ReauthMinutes` guards: always without the
/// setting or without security; otherwise when the request sent them, or
/// its session was opened or sent them again within those minutes.
pub(crate) fn signed_in_lately(db: &dyn Backend, svc: &Services) -> bool {
    db.database().is_none_or(|d| signed_in_lately_to(d, svc))
}

/// [`signed_in_lately`], for a database.
pub(crate) fn signed_in_lately_to(db: &Database, svc: &Services) -> bool {
    let security = db.config().security.clone();
    if security.reauth_minutes == 0 || security.mode == saltydb_core::SecurityMode::None {
        return true;
    }
    let within = std::time::Duration::from_secs(security.reauth_minutes.saturating_mul(60));
    match (&svc.sessions, &svc.session) {
        (Some(sessions), Some(token)) => sessions.proved_within(token, within),
        _ => false,
    }
}

/// The error for a change or an action `Security.ReauthMinutes` guards,
/// asked for by a session whose user gave their credentials longer ago.
pub(crate) fn sign_in_again(what: &str) -> Error {
    Error::sign_in_again(what)
}

/// `401` with a challenge: a client asks its user for the credentials
/// and sends the request again with them.
pub(crate) fn sign_in_again_reply(message: String) -> Reply {
    let mut r = Reply::error(401, "278", message);
    r.headers.push(("WWW-Authenticate", "Basic realm=\"SalTyDB\", Bearer".to_string()));
    r
}

/// The changes `Security.ReauthMinutes` guards: users, groups and their
/// memberships (the elements of `}Clients` and `}Groups` included),
/// application tokens made, and the cells of the control cubes (rights,
/// memberships, client properties), the attribute cubes excepted.
pub(crate) fn needs_fresh_sign_in(op: &Op) -> bool {
    match op {
        Op::CreateUser { .. }
        | Op::UpdateUser { .. }
        | Op::DeleteUser { .. }
        | Op::SetUserGroups { .. }
        | Op::CreateGroup { .. }
        | Op::DeleteGroup { .. }
        | Op::CreateApiToken { .. } => true,
        // (A control cube's rules decide its cells as much as a write does.)
        Op::WriteCells { cube, .. }
        | Op::SandboxWrite { cube, .. }
        | Op::IncrementCells { cube, .. }
        | Op::ClearCube { cube }
        | Op::SetRules { cube, .. }
        // (Deleted, a control cube's rights and memberships go as a clear
        // takes them.)
        | Op::DeleteCube { name: cube } => cube.starts_with('}') && !cube.starts_with(ATTRIBUTES_PREFIX),
        // (The elements of `}Clients` and `}Groups` are the users and the
        // groups: one deleted takes the user's or the group's memberships
        // with it, as `DeleteGroup` does.)
        Op::DeleteDimension { name: dimension }
        | Op::DeleteHierarchy { dimension, .. }
        | Op::AddElement { dimension, .. }
        | Op::DeleteElement { dimension, .. }
        | Op::DetachElement { dimension, .. }
        | Op::ReleaseElements { dimension }
        | Op::ReplaceHierarchy { dimension, .. } => {
            use saltydb_core::security::{CLIENTS, GROUPS};
            [CLIENTS, GROUPS].iter().any(|d| d.eq_ignore_ascii_case(dimension))
        }
        Op::Addressed { op, .. } => needs_fresh_sign_in(op),
        _ => false,
    }
}

fn denied(code: &'static str, message: &str) -> Error {
    Error::AccessDenied { code, message: message.into() }
}

/// `ReadOnlyUser` in `}ClientProperties`: the user writes no cells.
fn read_only_user(model: &Model, user: &str) -> bool {
    use saltydb_core::security::{CLIENTS, CLIENT_PROPERTIES};
    let Ok(cube) = model.cube(CLIENT_PROPERTIES) else { return false };
    let id = |d: &str, e: &str| -> Option<saltydb_core::ElementId> {
        let d = model.dimension(d).ok()?;
        d.default_hierarchy().and_then(|h| d.lookup_in(h, e).ok())
    };
    let (Some(u), Some(p)) = (id(CLIENTS, user), id(CLIENT_PROPERTIES, "ReadOnlyUser")) else { return false };
    matches!(model.read_cell(cube, &[u, p]), Ok(saltydb_core::CellValue::Number(n)) if n != 0.0)
}

pub(crate) fn check_ops(model: &Model, p: &saltydb_core::security::Principal, ops: &[Op]) -> saltydb_core::Result<()> {
    if p.admin {
        return Ok(());
    }
    // The administrators are out of a security administrator's reach, as
    // they are when it acts as another user: who is one, an administrator's
    // password, tokens and account are an administrator's to change. (A
    // security administrator made itself one otherwise.)
    use saltydb_core::security::{Principal, ADMIN, CLIENT_GROUPS, GROUPS};
    let is_admin = |user: &str| Principal::for_user(model, user).is_some_and(|u| u.admin);
    let admins_only = || denied("63", "ObjectSecurityNoAdminRights");
    for op in ops {
        // A write into a sandbox: the sandbox the user's or shared with the
        // user, then what a write to the cube needs, looked at in the cells
        // as they are. (They were copied whole into a write to be looked at.)
        if let Op::SandboxWrite { owner, name, .. } = op {
            if !model.sandbox(owner, name).is_some_and(|s| s.open_to(&p.user)) {
                return Err(Error::not_found("Sandbox", name.clone()));
            }
        }
        match op {
            Op::WriteCells { cube, cells } | Op::SandboxWrite { cube, cells, .. } => {
                if cube.starts_with(ATTRIBUTES_PREFIX) {
                    if !p.can_change_model() {
                        return Err(denied("63", "ObjectSecurityNoAdminRights"));
                    }
                } else if cube.starts_with('}') {
                    if !p.can_manage_security() {
                        return Err(denied("63", "ObjectSecurityNoAdminRights"));
                    }
                    // (Memberships written as cells: the same.)
                    if cube.eq_ignore_ascii_case(CLIENT_GROUPS) {
                        let admins = model
                            .dimension(GROUPS)
                            .ok()
                            .and_then(|g| g.default_hierarchy().and_then(|h| g.lookup_in(h, ADMIN).ok()));
                        if admins.is_some_and(|a| cells.iter().any(|c| c.coords.get(1) == Some(&a))) {
                            return Err(admins_only());
                        }
                    }
                } else {
                    let c = model.cube(cube)?;
                    if read_only_user(model, &p.user) {
                        return Err(denied("179", "SystemServerReadOnlyUserCanotWrite"));
                    }
                    if !p.cube_level(model, c.name()).can_write() {
                        return Err(denied("144", "No write access to the cube."));
                    }
                    let dims = model.cube_dimensions(c)?;
                    // Data reservations (administrators write anyway, as on the reference server).
                    if model.reservation_mode(c.name()) != saltydb_core::reservation::Mode::Off {
                        for cell in cells {
                            let names: Vec<&str> =
                                dims.iter().zip(&cell.coords).map(|(d, &e)| d.element_name(e)).collect();
                            match model.reservation_conflict(c.name(), &p.user, &names) {
                                Some("238") => {
                                    return Err(denied(
                                        "238",
                                        "The cell can be written only under a data reservation, and none is held.",
                                    ))
                                }
                                Some(_) => {
                                    return Err(denied("239", "The cell is in a region another user has reserved."))
                                }
                                None => {}
                            }
                        }
                    }
                    let security = p.cell_security(model, c);
                    let overlay = p.overlay(model, c);
                    for cell in cells {
                        if security
                            .as_ref()
                            .is_some_and(|s| !s.allows(&cell.coords, saltydb_core::security::Level::Write))
                            || overlay.as_ref().is_some_and(|o| o.locked(&cell.coords))
                        {
                            return Err(denied("149", "No write access to the cell."));
                        }
                        for (d, &e) in dims.iter().zip(&cell.coords) {
                            use saltydb_core::security::Level;
                            if !p.element_allows(model, d.name(), e, Level::Write) {
                                if p.element_allows(model, d.name(), e, Level::Read) {
                                    return Err(denied("149", "No write access to an element of the cell."));
                                }
                                return Err(Error::not_found("Element", d.element_name(e)));
                            }
                        }
                    }
                }
            }
            // Annotations: for whoever may read the cube.
            Op::SetAnnotation { annotation } => {
                if !p.cube_level(model, &annotation.cube).can_read() {
                    return Err(Error::not_found("Cube", annotation.cube.clone()));
                }
            }
            Op::DeleteAnnotation { id } => {
                if let Some(a) = model.annotations().get(id) {
                    if !p.cube_level(model, &a.cube).can_read() {
                        return Err(Error::not_found("Annotation", id.clone()));
                    }
                }
            }
            Op::CreatePrivateView { user, cube, .. }
            | Op::DeletePrivateView { user, cube, .. }
            | Op::PatchPrivateView { user, cube, .. } => {
                if !user.eq_ignore_ascii_case(&p.user) {
                    return Err(denied("63", "ObjectSecurityNoAdminRights"));
                }
                if !p.cube_level(model, cube).can_read() {
                    return Err(Error::not_found("Cube", cube.clone()));
                }
            }
            Op::CreatePrivateSubset { user, dimension, .. }
            | Op::DeletePrivateSubset { user, dimension, .. }
            | Op::AddPrivateSubsetElements { user, dimension, .. }
            | Op::RemovePrivateSubsetElements { user, dimension, .. } => {
                if !user.eq_ignore_ascii_case(&p.user) {
                    return Err(denied("63", "ObjectSecurityNoAdminRights"));
                }
                if !p.dimension_level(model, dimension).can_read() {
                    return Err(Error::not_found("Dimension", dimension.clone()));
                }
            }
            Op::SetLock { target, owner } => {
                use saltydb_core::ops::LockTarget;
                let level = match target {
                    LockTarget::Cube(c) => p.cube_level(model, c),
                    LockTarget::Dimension(d) => p.dimension_level(model, d),
                    LockTarget::Element { dimension, element } => {
                        let d = model.dimension(dimension)?;
                        let id = d
                            .default_hierarchy()
                            .and_then(|h| d.lookup_in(h, element).ok())
                            .ok_or_else(|| Error::not_found("Element", element.clone()))?;
                        p.element_level(model, d.name(), id)
                    }
                };
                // Only the holder (or an administrator) unlocks; a lock held
                // by someone else is not taken over.
                let held = model.lock_owner(target);
                if held.is_some_and(|h| !h.eq_ignore_ascii_case(&p.user)) {
                    return Err(denied("63", "ObjectSecurityNoAdminRights"));
                }
                if owner.is_some() && !level.can_lock() {
                    return Err(denied("64", "ObjectSecurityNoLockRights"));
                }
            }
            // Sandboxes: their owner's; a write needs what a write to the
            // cube needs, from the owner or a user the sandbox is shared with.
            Op::CreateSandbox { owner, .. } | Op::DeleteSandbox { owner, .. } | Op::ShareSandbox { owner, .. } => {
                if !owner.eq_ignore_ascii_case(&p.user) {
                    return Err(denied("63", "ObjectSecurityNoAdminRights"));
                }
                if matches!(op, Op::CreateSandbox { .. }) && !p.capability(model, "UseSandbox") {
                    return Err(denied("63", "CapabilityDenied: UseSandbox"));
                }
            }
            Op::DiscardSandbox { owner, name, .. } | Op::CopySandbox { owner, name, .. } => {
                if !model.sandbox(owner, name).is_some_and(|s| s.open_to(&p.user)) {
                    return Err(Error::not_found("Sandbox", name.clone()));
                }
            }
            Op::SetHolds { user, cube, .. } => {
                if !user.eq_ignore_ascii_case(&p.user) {
                    return Err(denied("63", "ObjectSecurityNoAdminRights"));
                }
                if !p.cube_level(model, cube).can_read() {
                    return Err(Error::not_found("Cube", cube.clone()));
                }
            }
            // A user's own application tokens; anyone's for security admins.
            Op::CreateApiToken { user, .. } | Op::DeleteApiToken { user, .. } => {
                if !user.eq_ignore_ascii_case(&p.user) && (!p.can_manage_security() || is_admin(user)) {
                    return Err(denied("63", "ObjectSecurityNoAdminRights"));
                }
            }
            // A user's own password and friendly name are theirs to change
            // (whether they are enabled, and their groups, are not).
            Op::UpdateUser { name, enabled: None, .. } if name.eq_ignore_ascii_case(&p.user) => {}
            Op::CreateUser { .. }
            | Op::UpdateUser { .. }
            | Op::DeleteUser { .. }
            | Op::CreateGroup { .. }
            | Op::DeleteGroup { .. }
            | Op::SetUserGroups { .. } => {
                if !p.can_manage_security() {
                    return Err(denied("63", "ObjectSecurityNoAdminRights"));
                }
                let reaches_admins = match op {
                    Op::UpdateUser { name, .. } | Op::DeleteUser { name } => is_admin(name),
                    Op::SetUserGroups { user, groups } => {
                        is_admin(user) || groups.iter().any(|g| g.eq_ignore_ascii_case(ADMIN))
                    }
                    Op::DeleteGroup { name } => name.eq_ignore_ascii_case(ADMIN),
                    _ => false,
                };
                if reaches_admins {
                    return Err(admins_only());
                }
            }
            _ => {
                if !p.can_change_model() {
                    return Err(denied("63", "ObjectSecurityNoAdminRights"));
                }
            }
        }
    }
    Ok(())
}

const ATTRIBUTES_PREFIX: &str = "}ElementAttributes_";

impl Backend for Secured<'_> {
    fn model(&self) -> Arc<Model> {
        self.inner.model()
    }
    fn execute(&mut self, ops: Vec<Op>) -> saltydb_core::Result<()> {
        if !self.fresh && ops.iter().any(needs_fresh_sign_in) {
            return Err(sign_in_again("A change to users, groups, security or tokens"));
        }
        let model = self.inner.model();
        check_ops(&model, &self.principal, &ops)?;
        self.inner.execute(ops)
    }
    fn executor_for_cube(&self, cube: &str) -> Option<Arc<saltydb_core::executor::ShardExecutor>> {
        self.inner.executor_for_cube(cube)
    }
    fn read_cell(&self, model: &Model, cube: &Cube, coords: &[ElementId]) -> saltydb_core::Result<CellValue> {
        self.inner.read_cell(model, cube, coords)
    }
    fn database(&self) -> Option<&Arc<Database>> {
        self.inner.database()
    }
}

/// What a request runs against: the database itself, or a transaction
/// (for `$batch` atomicity groups).
pub trait Backend {
    fn model(&self) -> Arc<Model>;
    fn execute(&mut self, ops: Vec<Op>) -> saltydb_core::Result<()>;
    /// Executor of the shard owning `cube` (None: run on the caller's thread,
    /// e.g. inside a transaction that holds the database's write lock).
    fn executor_for_cube(&self, _cube: &str) -> Option<Arc<saltydb_core::executor::ShardExecutor>> {
        None
    }
    /// Reads one cell (from another node when the cube lives there).
    fn read_cell(&self, model: &Model, cube: &Cube, coords: &[ElementId]) -> saltydb_core::Result<CellValue> {
        model.read_cell(cube, coords)
    }
    /// The database itself, when this backend is not a transaction.
    fn database(&self) -> Option<&Arc<Database>> {
        None
    }
    /// The sandbox the request works in, as (owner, name).
    fn sandbox(&self) -> Option<(String, String)> {
        None
    }
    /// The subsets of the request's session.
    fn session_subsets(&self) -> Vec<crate::session_subsets::Entry> {
        Vec::new()
    }
}

impl Backend for Arc<Database> {
    fn model(&self) -> Arc<Model> {
        Database::model(self)
    }
    fn executor_for_cube(&self, cube: &str) -> Option<Arc<saltydb_core::executor::ShardExecutor>> {
        Database::executor_for_cube(self, cube)
    }
    fn read_cell(&self, model: &Model, cube: &Cube, coords: &[ElementId]) -> saltydb_core::Result<CellValue> {
        saltydb_core::mdx::CellSource::read_cell(&**self, model, cube, coords)
    }
    fn database(&self) -> Option<&Arc<Database>> {
        Some(self)
    }
    fn execute(&mut self, ops: Vec<Op>) -> saltydb_core::Result<()> {
        Database::execute(self, ops).map(|_| ())
    }
}

impl Backend for saltydb_core::Transaction<'_> {
    fn model(&self) -> Arc<Model> {
        saltydb_core::Transaction::model(self)
    }
    fn execute(&mut self, ops: Vec<Op>) -> saltydb_core::Result<()> {
        saltydb_core::Transaction::execute(self, ops)
    }
}

/// Maps engine errors onto the HTTP statuses and error codes clients act on
/// (the reference server's); the texts are SalTyDB's own.
impl From<Error> for Reply {
    fn from(e: Error) -> Reply {
        match &e {
            Error::NotFound { kind: "Edge", name } if name.is_empty() => {
                Reply::error(404, "278", "No such edge: an edge is named by its parent and its component.")
            }
            Error::NotFound { .. } => Reply::error(404, "278", e.to_string()),
            // (A name taken in this node's model may have been freed through
            // another node a moment before.)
            Error::AlreadyExists { kind: "Dimension", .. } => {
                Reply::error(400, "52", e.to_string()).retried_if_behind()
            }
            Error::AlreadyExists { .. } => Reply::error(400, "278", e.to_string()).retried_if_behind(),
            Error::InvalidName { .. } => Reply::error(400, "54", e.to_string()),
            Error::Cycle { .. } => Reply::error(400, "29", e.to_string()),
            Error::DuplicateEdge { .. } => Reply::error(400, "24", e.to_string()),
            Error::LeafTypeConflict(_) => Reply::error(400, "271", e.to_string()),
            Error::LeafConsolidation(_) => Reply::error(400, "272", e.to_string()),
            Error::LeavesConsolidation => Reply::error(400, "275", e.to_string()),
            Error::TextComponent(_) => Reply::error(400, "26", e.to_string()),
            Error::InUse(_) => Reply::error(400, "31", e.to_string()),
            Error::ConsolidatedWrite(_) => Reply::error(400, "148", e.to_string()),
            Error::RuleApplies(_) => Reply::error(400, "147", e.to_string()),
            Error::StringCellUpdate(_) => Reply::error(400, "285", e.to_string()),
            Error::NotUpdatable(_) => Reply::error(400, "188", e.to_string()),
            Error::ConsolidationHold(m) => Reply::error(400, "184", m.clone()),
            Error::SpreadConsolidationRule => Reply::error(400, "185", e.to_string()),
            Error::AccessDenied { code, message } => Reply { denied: true, ..Reply::error(400, code, message.clone()) },
            Error::SignInAgain(_) => sign_in_again_reply(e.to_string()),
            Error::TypeMismatch(m) => Reply::error(400, "143", sentence(m)),
            Error::WrongArity { .. } => Reply::error(400, "500", e.to_string()),
            Error::Invalid(m) => Reply::error(400, "278", sentence(m)),
            Error::MemoryLimit(_) => Reply::error(500, "88", e.to_string()),
            Error::Cancelled => Reply::error(500, "174", e.to_string()),
            Error::LockTimeout(_) | Error::Deadlock(_) => Reply::error(409, "278", e.to_string()),
            // The cluster cannot serve the request now (no leader, a node
            // that stopped answering): the service is unavailable, the
            // request was not wrong and the server is not broken.
            Error::Cluster { sent, message } => Reply::error(
                503,
                "503",
                sentence(&if *sent { message.clone() } else { format!("not sent: {message}") }),
            ),
            Error::Config(_) | Error::Log(_) | Error::Stored(_) | Error::Remote(_) | Error::Io(_) => {
                Reply::error(500, "500", e.to_string())
            }
        }
    }
}

/// A request refused as malformed (400); the text made a sentence.
pub(crate) fn bad_request(msg: impl Into<String>) -> Reply {
    Reply::error(400, "278", sentence(&msg.into()))
}

fn unresolved(name: &str, on: &str) -> Reply {
    match on {
        "EntityContainer" => Reply::error(404, "278", format!("'{name}' is not a resource of this service.")),
        _ => Reply::error(404, "278", format!("'{name}' is not a property or action of {on}.")),
    }
}

pub(crate) type R<T> = std::result::Result<T, Reply>;

pub struct Request<'a> {
    pub method: &'a str,
    /// Percent-decoded resource path relative to the service root.
    pub path: &'a str,
    /// Raw query string.
    pub query: Option<&'a str>,
    pub body: &'a [u8],
    /// A document's content, received into this file instead of `body`
    /// (see `contents::upload_file`).
    pub upload: Option<&'a std::path::Path>,
    pub conditions: Conditions,
}

/// What a request's headers ask of the entity it names and of the answer.
#[derive(Debug, Clone, Default)]
pub struct Conditions {
    /// `If-Match`: the request is for an entity with one of these tags.
    pub if_match: Option<String>,
    /// `If-None-Match`: ... with none of them.
    pub if_none_match: Option<String>,
    /// `Accept: application/json;odata.metadata=none`.
    pub plain: bool,
    /// `Accept` names only kinds of content the service does not give
    /// (`text/csv`).
    pub unacceptable: bool,
}

impl Conditions {
    /// Whether the `Accept` values given leave out every kind of content the
    /// service answers with (none given: any).
    pub fn unacceptable<'a>(accept: impl Iterator<Item = &'a str>) -> bool {
        const GIVEN: &[&str] = &[
            "*/*",
            "application/*",
            "application/json",
            "application/xml",
            "application/octet-stream",
            "application/http",
            "multipart/mixed",
            "text/*",
            "text/plain",
            "text/xml",
            "text/html",
        ];
        let mut any = false;
        for value in accept {
            for range in value.split(',') {
                let kind = range.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
                if kind.is_empty() {
                    continue;
                }
                any = true;
                if GIVEN.contains(&kind.as_str()) {
                    return false;
                }
            }
        }
        any
    }
}

/// The tags an `If-Match` or `If-None-Match` names.
enum Tags {
    Any,
    Of(Vec<String>),
}

impl Tags {
    /// (`*`, any entity there is, is taken in `If-Match` only, as on the
    /// reference server.)
    fn parse(text: &str, any: bool) -> R<Tags> {
        let malformed = || bad_request("Malformed If-Match/If-None-Match header");
        let mut rest = text.trim();
        if rest == "*" {
            return if any { Ok(Tags::Any) } else { Err(malformed()) };
        }
        let mut tags = Vec::new();
        loop {
            let start = rest.strip_prefix("W/").unwrap_or(rest);
            let end = start.strip_prefix('"').and_then(|t| t.find('"')).ok_or_else(malformed)?;
            let len = rest.len() - start.len() + end + 2;
            tags.push(rest[..len].to_string());
            rest = rest[len..].trim_start();
            if rest.is_empty() {
                return Ok(Tags::Of(tags));
            }
            rest = rest.strip_prefix(',').ok_or_else(malformed)?.trim_start();
        }
    }

    /// Whether an entity's tag is among them (there is none on what has no
    /// tag: a collection, an action, what is not there).
    fn hold(&self, tag: Option<&str>) -> bool {
        match self {
            Tags::Any => true,
            Tags::Of(tags) => tag.is_some_and(|t| tags.iter().any(|x| x == t)),
        }
    }
}

/// Requests that change an entity if it still has a tag, one at a time:
/// two of one tag must not both find it.
static CONDITIONAL: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// A reply's entity tag.
fn tag_of(reply: &Reply) -> Option<String> {
    if let Some((_, tag)) = reply.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("ETag")) {
        return Some(tag.clone());
    }
    match &reply.body {
        Body::Json(v) => v.get("@odata.etag").and_then(Value::as_str).map(String::from),
        _ => None,
    }
}

/// A request run where its conditions hold: `412` where the entity has not
/// the tag `If-Match` names, `304` for a read of one that has a tag
/// `If-None-Match` names. What a write leaves unchanged is told before it
/// is run; a read is answered by its own reply's tag.
fn dispatch_if(db: &mut dyn Backend, svc: &Services, req: &Request) -> R<Reply> {
    let c = &req.conditions;
    if c.if_match.is_none() && c.if_none_match.is_none() {
        return dispatch_inner(db, svc, req);
    }
    let wanted = c.if_match.as_deref().map(|t| Tags::parse(t, true)).transpose()?;
    let unwanted = c.if_none_match.as_deref().map(|t| Tags::parse(t, false)).transpose()?;
    let failed = || Reply::error(412, "278", "");
    if req.method == "GET" {
        let reply = dispatch_inner(db, svc, req)?;
        if reply.status >= 400 {
            return Ok(reply);
        }
        let tag = tag_of(&reply);
        if wanted.is_some_and(|t| !t.hold(tag.as_deref())) {
            return Err(failed());
        }
        return Ok(match unwanted.is_some_and(|t| t.hold(tag.as_deref())) {
            true => Reply::new(304, Body::Empty),
            false => reply,
        });
    }
    let _one = CONDITIONAL.lock();
    let tag = match (&wanted, &unwanted) {
        (None | Some(Tags::Any), None) => None,
        _ => {
            let read =
                Request { method: "GET", query: None, body: &[], upload: None, conditions: Default::default(), ..*req };
            dispatch_inner(db, svc, &read).ok().filter(|r| r.status < 400).and_then(|r| tag_of(&r))
        }
    };
    if wanted.is_some_and(|t| !t.hold(tag.as_deref())) || unwanted.is_some_and(|t| t.hold(tag.as_deref())) {
        return Err(failed());
    }
    dispatch_inner(db, svc, req)
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

/// Formats numbers the way the reference server does: integral values without a fraction.
pub(crate) fn num(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 {
        Value::from(n as i64)
    } else {
        Value::from(n)
    }
}

/// A time as ISO 8601 UTC to the microsecond.
pub(crate) fn iso_us(us: u64) -> String {
    let ms = iso_ms(us / 1000);
    match ms.strip_suffix('Z') {
        Some(head) => format!("{head}{:03}Z", us % 1000),
        None => ms,
    }
}

/// A time as ISO 8601 UTC to the second (`2026-11-16T17:42:16Z`).
pub(crate) fn iso_seconds(ms: u64) -> String {
    let full = iso_ms(ms);
    match full.find('.') {
        Some(i) => format!("{}Z", &full[..i]),
        None => full,
    }
}

pub(crate) use saltydb_core::time::iso_ms;

/// The entity tag of an entity's rendered properties: a weak tag, a
/// 160-bit hash of the entity's full representation.
pub(crate) fn entity_tag(seed: &str, props: &Map<String, Value>) -> String {
    etag(seed, props)
}

fn etag(seed: &str, props: &Map<String, Value>) -> String {
    // The seed, a zero byte and the properties as compact JSON, in a
    // buffer the thread keeps.
    thread_local! {
        static BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    BUF.with(|buf| {
        let mut buf = buf.borrow_mut();
        buf.clear();
        buf.extend_from_slice(seed.as_bytes());
        buf.push(0);
        let _ = serde_json::to_writer(&mut *buf, props);
        let hex = tag_hex(&buf);
        format!("W/\"{}\"", std::str::from_utf8(&hex).expect("hex digits"))
    })
}

/// The 160 bits of an entity tag as hex digits: three hashes of the bytes,
/// taken eight at a time (a listing of 200,000 elements makes 200,000 of
/// these).
fn tag_hex(bytes: &[u8]) -> [u8; 40] {
    const K: [u64; 3] = [0x9E37_79B9_7F4A_7C15, 0xC2B2_AE3D_27D4_EB4F, 0x1656_67B1_9E37_79F9];
    let mut h = [0xcbf2_9ce4_8422_2325u64, 0x8422_2325_cbf2_9ce4, 0x9e37_79b9_7f4a_7c15];
    let mut mix = |w: u64| {
        for (x, k) in h.iter_mut().zip(K) {
            *x = (*x ^ w).wrapping_mul(k);
            *x ^= *x >> 29;
        }
    };
    let (words, rest) = bytes.as_chunks::<8>();
    for w in words {
        mix(u64::from_le_bytes(*w));
    }
    let mut last = [0u8; 8];
    last[..rest.len()].copy_from_slice(rest);
    mix(u64::from_le_bytes(last));
    mix(bytes.len() as u64);
    let mut out = [0u8; 40];
    for (i, o) in out.iter_mut().enumerate() {
        let nibble = (h[i / 16] >> (60 - 4 * (i % 16))) & 15;
        *o = b"0123456789abcdef"[nibble as usize];
    }
    out
}

/// OData key segment for context URLs: quotes doubled, URL-special
/// characters percent-encoded (the reference server encodes e.g. `}` as `%7D`).
pub(crate) fn key(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    out.push_str("('");
    for c in name.chars() {
        match c {
            '\'' => out.push_str("''"),
            '{' | '}' | ' ' | '/' | '#' | '?' | '%' | '"' | '&' => out.push_str(&format!("%{:02X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push_str("')");
    out
}

/// An entity's path within its set, `Set('name')` (see [`key`]): what
/// its `@odata.id`, its `Location` and its context are written with.
pub(crate) fn entity(set: &str, name: &str) -> String {
    format!("{set}{}", key(name))
}

pub(crate) fn cube_node(model: &Model, c: &Arc<Cube>) -> Node {
    Node::Cube(c.clone(), model.cube_rules(c).map(|r| Arc::from(r.text.as_str())))
}

/// Adds a cube's or a dimension's attributes (`}CubeAttributes`,
/// `}DimensionAttributes`) to its `Attributes`, after `Caption`.
fn object_attributes(model: &Model, node: &Node, props: &mut Map<String, Value>) {
    use saltydb_core::security::{CUBES, CUBE_ATTRIBUTES, DIMENSIONS, DIMENSION_ATTRIBUTES};
    let (objects, attrs, name) = match node {
        Node::Cube(c, _) => (CUBES, CUBE_ATTRIBUTES, c.name()),
        Node::Dimension(d) => (DIMENSIONS, DIMENSION_ATTRIBUTES, d.name()),
        _ => return,
    };
    let Some(Value::Object(out)) = props.get_mut("Attributes") else { return };
    let (Ok(cube), Ok(od), Ok(ad)) = (model.cube(attrs), model.dimension(objects), model.dimension(attrs)) else {
        return;
    };
    let (Some(oh), Some(ah)) = (od.default_hierarchy(), ad.default_hierarchy()) else { return };
    let Ok(obj) = od.lookup_in(oh, name) else { return };
    for i in 0..ah.len() {
        let Some(a) = ah.member_at(i) else { continue };
        let value = match model.read_cell(cube, &[obj, a]) {
            Ok(CellValue::Number(x)) => json!(x),
            Ok(CellValue::String(t)) => json!(t),
            _ => Value::Null,
        };
        out.insert(ad.element_name(a).to_string(), value);
    }
}

/// Properties worked out from the model: a cube's drill rules, a cell's
/// drill-through.
fn model_props(model: &Model, node: &Node, props: &mut Map<String, Value>) {
    match node {
        Node::Cube(c, _) if props.contains_key("DrillthroughRules") => {
            props.insert(
                "DrillthroughRules".into(),
                saltydb_core::drill::rules(model, c.name()).map_or(Value::Null, Value::String),
            );
        }
        Node::Cell(cs, i) if props.contains_key("HasDrillthrough") => {
            let has = cs.cells.read().get(*i).is_some_and(|c| has_drillthrough(model, cs, c.coords.as_deref()));
            props.insert("HasDrillthrough".into(), has.into());
        }
        _ => {}
    }
}

/// Whether a cell of a cellset has a drill whose process exists.
fn has_drillthrough(model: &Model, cs: &crate::cellset::Cellset, coords: Option<&[ElementId]>) -> bool {
    match (&cs.database, coords, model.cube(&cs.cube)) {
        (None, Some(coords), Ok(cube)) => !saltydb_core::drill::scripts(model, cube, coords).is_empty(),
        _ => false,
    }
}

fn caption(name: &str) -> Value {
    json!({ "Caption": name })
}

fn hier<'a>(d: &'a Dimension, h: &str) -> &'a saltydb_core::Hierarchy {
    d.hierarchy(h).expect("hierarchy resolved during navigation")
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

enum Target2 {
    Collection {
        parent: Option<Node>,
        name: String,
    },
    Entity(Node),
    Action {
        parent: Node,
        name: String,
    },
    /// Unbound action at the service root (`ExecuteMDX`, ...).
    RootAction(String),
    /// A native view's `Columns`, `Rows` or `Titles` property.
    ViewAxis {
        view: Node,
        axis: &'static str,
    },
    /// A property of an entity (its path in the entity, its value), or the
    /// value alone (`/$value`).
    Property {
        of: Node,
        path: String,
        value: Value,
        raw: bool,
    },
}

fn resolve(model: &Model, svc: &Services, segs: &[Segment]) -> R<Target2> {
    let mut cur: Option<Target2> = None;
    for seg in segs {
        let next = match (&cur, &seg.key) {
            (None, None)
                if [
                    "executemdx",
                    "executemdxsetexpression",
                    "saltydb.addnode",
                    "saltydb.removenode",
                    "saltydb.rebalance",
                    "saltydb.backup",
                    "saltydb.purgedeleted",
                    "saltydb.forgetuser",
                    "saltydb.clusterstatus",
                    "saltydb.accessreview",
                ]
                .contains(&seg.name.to_ascii_lowercase().as_str()) =>
            {
                Target2::RootAction(seg.name.to_ascii_lowercase())
            }
            (None, None) if seg.name.eq_ignore_ascii_case("ActiveUser") => {
                let p = principal();
                match user_node(model, &p.user) {
                    Some(n) => Target2::Entity(n),
                    None => Target2::Entity(Node::User(
                        Box::new(saltydb_core::security::UserInfo {
                            name: p.user.clone(),
                            friendly_name: p.user.clone(),
                            enabled: true,
                            password_hash: None,
                            tokens: Vec::new(),
                            password_set_ms: None,
                            earlier_passwords: Vec::new(),
                            last_active_ms: 0,
                        }),
                        p.groups.clone(),
                    )),
                }
            }
            (None, None) if seg.name.eq_ignore_ascii_case("ActiveSession") => Target2::Entity(Node::Session),
            (None, None) => {
                // (Named as the service names it: `dimensions` is none.)
                let Some(canonical) = root_collection(&seg.name).filter(|c| *c == seg.name) else {
                    return Err(unresolved(&seg.name, "EntityContainer"));
                };
                Target2::Collection { parent: None, name: canonical.to_string() }
            }
            (None, Some(k)) if seg.name.eq_ignore_ascii_case("Cellsets") => {
                let Key::Single(id) = k else {
                    return Err(bad_request("expected a cellset id"));
                };
                Target2::Entity(Node::Cellset(
                    svc.cellsets
                        .get(id, &svc.identity.user)
                        .ok_or_else(|| Reply::from(Error::not_found("Cellset", id.clone())))?,
                ))
            }
            (None, Some(Key::Named(none))) if none.is_empty() => match root_function(&seg.name) {
                Some((function, _)) => Target2::Collection { parent: None, name: function.to_string() },
                None => return Err(unresolved(&seg.name, "EntityContainer")),
            },
            (None, Some(_)) if root_collection(&seg.name).is_some_and(|c| c != seg.name) => {
                return Err(unresolved(&seg.name, "EntityContainer"));
            }
            (None, Some(k)) => Target2::Entity(root_key(model, &seg.name, k)?),
            (Some(Target2::Entity(n @ Node::View(..))), None) if view_type_cast(&seg.name).is_some() => {
                Target2::Entity(n.clone())
            }
            (Some(Target2::Entity(n @ Node::View(_, v, _))), None)
                if matches!(v.kind, saltydb_core::view::ViewKind::Native(_)) && axis_name(&seg.name).is_some() =>
            {
                Target2::ViewAxis { view: n.clone(), axis: axis_name(&seg.name).unwrap_or_default() }
            }
            (Some(Target2::Entity(n)), None) if seg.name.contains('.') => {
                Target2::Action { parent: n.clone(), name: seg.name.clone() }
            }
            (Some(Target2::Entity(n)), None) => {
                let Some(canonical) = n.nav_props().iter().find(|p| p.eq_ignore_ascii_case(&seg.name)) else {
                    let props = n.props();
                    let Some((path, value)) = props.into_iter().find(|(p, _)| *p == seg.name && !p.contains('@'))
                    else {
                        return Err(unresolved(&seg.name, n.type_name()));
                    };
                    cur = Some(Target2::Property { of: n.clone(), path, value, raw: false });
                    continue;
                };
                // The collections that can be huge are known to be
                // collections without listing them.
                let large = matches!(
                    (n, canonical.to_ascii_lowercase().as_str()),
                    (Node::Hierarchy(..), "elements" | "edges")
                        | (Node::Level(..) | Node::Hierarchy(..), "members")
                        | (Node::Element(..), "components")
                );
                if large {
                    cur = Some(Target2::Collection { parent: Some(n.clone()), name: canonical.to_string() });
                    continue;
                }
                match n.nav(model, canonical) {
                    Some(Nav::One(one)) => Target2::Entity(one),
                    Some(Nav::Null(kind)) => return Err(Error::not_found(kind, seg.name.clone()).into()),
                    Some(Nav::Many(_)) => Target2::Collection { parent: Some(n.clone()), name: canonical.to_string() },
                    None => return Err(unresolved(&seg.name, n.type_name())),
                }
            }
            (Some(Target2::Entity(n)), Some(k)) => Target2::Entity(n.nav_key(model, &seg.name, k)?),
            (Some(Target2::Property { of, path, value, raw: false }), None) if seg.name == "$value" => {
                Target2::Property { of: of.clone(), path: path.clone(), value: value.clone(), raw: true }
            }
            // A property of a property: an attribute.
            (Some(Target2::Property { of, path, value: Value::Object(m), raw: false }), None) => {
                // (One that is there without a value is null.)
                let unset = match of {
                    Node::Element(d, ..) => d.attribute(&seg.name).is_some(),
                    _ => false,
                };
                let value = match m.get(&seg.name) {
                    Some(v) => v.clone(),
                    None if unset => Value::Null,
                    None => return Err(unresolved(&seg.name, path)),
                };
                Target2::Property { of: of.clone(), path: format!("{path}/{}", seg.name), value, raw: false }
            }
            (Some(_), _) => return Err(bad_request(format!("unexpected path segment '{}'", seg.name))),
        };
        cur = Some(next);
    }
    cur.ok_or_else(|| unresolved("", "EntityContainer"))
}

fn collection_items(model: &Model, parent: &Option<Node>, name: &str) -> Vec<Node> {
    match parent {
        None => root_nav(model, name).map(|(_, v)| v).unwrap_or_default(),
        Some(p) => match p.nav(model, name) {
            Some(Nav::Many(v)) => v,
            _ => Vec::new(),
        },
    }
}

/// A collection's entities: a hierarchy's elements made as they are taken
/// (all of them were listed for a page of a few, about 100 bytes an
/// element: peak memory audit 20), others listed.
enum Entities<'a> {
    Listed(Vec<Node>),
    Made(Box<dyn Iterator<Item = Node> + 'a>),
}

impl Entities<'_> {
    /// `pick_items` of them.
    fn pick(self, model: &Model, opts: &QueryOptions, limit: Option<usize>, count_all: bool) -> R<(Vec<Node>, usize)> {
        match self {
            Entities::Listed(list) => pick_list(model, list, opts, limit, count_all),
            Entities::Made(made) => pick_items(model, made, opts, limit, count_all),
        }
    }

    fn first(self) -> Option<Node> {
        match self {
            Entities::Listed(list) => list.into_iter().next(),
            Entities::Made(mut made) => made.next(),
        }
    }
}

fn collection_iter<'a>(model: &'a Model, parent: &'a Option<Node>, name: &str) -> Entities<'a> {
    if let Some(Node::Hierarchy(d, h)) = parent {
        let p = principal();
        if name.eq_ignore_ascii_case("elements") && p.dimension_level(model, d.name()).can_read() {
            let shared: Arc<str> = h.as_str().into();
            return Entities::Made(Box::new(
                hier(d, h)
                    .members()
                    .filter(move |id| p.element_allows(model, d.name(), *id, saltydb_core::security::Level::Read))
                    .map(move |id| Node::Element(d.clone(), shared.clone(), id)),
            ));
        }
    }
    Entities::Listed(collection_items(model, parent, name))
}

fn collection_context_path(parent: &Option<Node>, name: &str) -> String {
    match parent {
        None => root_function(name).map_or(name, |(_, of)| of).to_string(),
        Some(p) => p.nav_collection_path(name),
    }
}

/// Answers a request. One that names what a node of a cluster does not know
/// (or names as new what it still holds) is answered again where its
/// catalog was behind: a cube made through another node a moment before was
/// not found here until the change came, an edge to an element made so was
/// refused, and so was a view of a name freed so as taken.
pub fn dispatch(db: &mut dyn Backend, svc: &Services, req: &Request) -> Reply {
    // (A node alone has nothing to be behind; a transaction goes on with
    // the model it began with. A request not found has changed nothing.)
    let behind = match (&svc.cluster, db.database()) {
        (Some(cluster), Some(own)) => Some((cluster.clone(), own.clone(), own.visible_catalog())),
        _ => None,
    };
    let reply = dispatch_once(db, svc, req);
    // A refusal of what the user's rights do not allow is written to the
    // audit log (an access trail lists denials as well as sign-ins).
    if reply.denied {
        if let Some(own) = db.database() {
            crate::auth::audit_refusal(own, &svc.identity.user, req.method, req.path);
        }
    }
    match behind {
        Some((cluster, own, from)) if not_found(&reply, req) => {
            cluster.catch_up_catalog(&own);
            if own.visible_catalog() == from {
                return reply;
            }
            dispatch_once(db, svc, req)
        }
        _ => reply,
    }
}

/// Whether a request named something that is not there, or was refused for
/// what the model holds (a query says so of its cube and members as of any
/// other mistake in it). One that ran code is never answered again: a
/// process or chore that failed (a name it made taken by then, one it named
/// not found) may have committed, written files or run commands first.
fn not_found(reply: &Reply, req: &Request) -> bool {
    match reply.retry {
        Retry::Never => false,
        Retry::IfBehind => true,
        Retry::ByStatus => {
            reply.status == 404
                || reply.status == 400 && req.path.trim_matches('/').to_ascii_lowercase().starts_with("executemdx")
        }
    }
}

fn dispatch_once(db: &mut dyn Backend, svc: &Services, req: &Request) -> Reply {
    let principal = std::rc::Rc::new(svc.identity.principal());
    let model = db.model();
    let attributes = model.has_attribute_rules().then(|| Attributes { db: db.database().cloned(), model });
    let scope = RequestScope::enter(principal.clone(), svc.sessions.clone(), attributes.clone());
    let fresh = signed_in_lately(&*db, svc);
    let mut secured = Secured { inner: db, principal, fresh };
    // The session's own subsets are part of the model the request sees.
    let mine = svc.session_subsets.of(&svc.session_key());
    let run = |b: &mut dyn Backend| match mine.is_empty() {
        true => dispatch_secured(b, svc, req),
        false => {
            dispatch_secured(&mut InSession { inner: b, subsets: mine.clone(), seen: Default::default() }, svc, req)
        }
    };
    // Changes are logged for the request's user.
    let user = secured.principal.user.clone();
    let mut reply = saltydb_core::audit::act_as(&user, || match sandbox_of(&secured, req) {
        Ok(None) => run(&mut secured),
        Ok(Some((owner, name))) => run(&mut Sandboxed { inner: &mut secured, owner, name }),
        Err(reply) => reply,
    });
    drop(scope);
    // A streamed body is written later, on another thread: as this request.
    if let Body::Stream(f) = &reply.body {
        let (f, identity, sessions) = (f.clone(), svc.identity.clone(), svc.sessions.clone());
        reply.body = Body::Stream(Arc::new(move |w| {
            let _scope =
                RequestScope::enter(std::rc::Rc::new(identity.principal()), sessions.clone(), attributes.clone());
            f(w)
        }));
    }
    reply
}

/// The sandbox a request works in (`!sandbox=<name>` in its query), as
/// (owner, name): the caller's own, or one shared with them.
fn sandbox_of(db: &dyn Backend, req: &Request) -> Result<Option<(String, String)>, Reply> {
    let named = QueryOptions::parse_query(req.query).ok().and_then(|(_, p)| p.get("!sandbox").cloned());
    let Some(name) = named.filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case("[Base]")) else { return Ok(None) };
    // Requests about the sandboxes themselves work on the base data, and
    // so do chores. (A process run inside a sandbox reads and writes its
    // cells there: see `process::run`.)
    let path = req.path.trim_matches('/').to_ascii_lowercase();
    if ["sandboxes", "compileprocess", "chores"].iter().any(|p| path.starts_with(p)) {
        return Ok(None);
    }
    match db.model().sandbox(&principal().user, &name) {
        Some(s) => Ok(Some((s.owner.clone(), s.name.clone()))),
        // (A bad request, as the reference server answers it, not a missing resource.)
        None => Err(Reply::error(400, "248", format!("Sandbox \"{name}\" not found.")).retried_if_behind()),
    }
}

/// A request of a session that has subsets of its own: the model it sees
/// holds them.
struct InSession<'a> {
    inner: &'a mut dyn Backend,
    subsets: Vec<crate::session_subsets::Entry>,
    /// The view of the model last asked for.
    seen: std::cell::RefCell<Option<(Arc<Model>, Arc<Model>)>>,
}

impl Backend for InSession<'_> {
    fn model(&self) -> Arc<Model> {
        let base = self.inner.model();
        let mut seen = self.seen.borrow_mut();
        if let Some((of, view)) = seen.as_ref() {
            if Arc::ptr_eq(of, &base) {
                return view.clone();
            }
        }
        let view = Arc::new(base.with_session_subsets(&self.subsets));
        *seen = Some((base, view.clone()));
        view
    }
    fn execute(&mut self, ops: Vec<Op>) -> saltydb_core::Result<()> {
        self.inner.execute(ops)
    }
    fn executor_for_cube(&self, cube: &str) -> Option<Arc<saltydb_core::executor::ShardExecutor>> {
        self.inner.executor_for_cube(cube)
    }
    fn read_cell(&self, model: &Model, cube: &Cube, coords: &[ElementId]) -> saltydb_core::Result<CellValue> {
        self.inner.read_cell(model, cube, coords)
    }
    fn database(&self) -> Option<&Arc<Database>> {
        self.inner.database()
    }
    fn sandbox(&self) -> Option<(String, String)> {
        self.inner.sandbox()
    }
    fn session_subsets(&self) -> Vec<crate::session_subsets::Entry> {
        self.subsets.clone()
    }
}

/// A request made inside a sandbox: it reads the model as the sandbox
/// shows it, and its cell writes go to the sandbox.
struct Sandboxed<'a> {
    inner: &'a mut dyn Backend,
    owner: String,
    name: String,
}

impl Backend for Sandboxed<'_> {
    fn model(&self) -> Arc<Model> {
        let model = self.inner.model();
        match model.sandbox(&self.owner, &self.name) {
            Some(s) => {
                // On a cluster, this node's copies of the cubes the sandbox
                // lies over first take in what it has seen written (the
                // overlays read their base as it is when they are made: a
                // write made through this node a moment before showed
                // through as the value before it).
                if let Some(db) = self.inner.database() {
                    for base in s.cubes().iter().filter_map(|c| model.cube(c).ok()) {
                        let _ = db.serves_reads(base);
                    }
                }
                s.view(&model)
            }
            None => model,
        }
    }
    fn execute(&mut self, ops: Vec<Op>) -> saltydb_core::Result<()> {
        let mut out = Vec::with_capacity(ops.len());
        for op in ops {
            out.push(match op {
                Op::WriteCells { cube, cells } if !cube.starts_with('}') => {
                    Op::SandboxWrite { owner: self.owner.clone(), name: self.name.clone(), cube, cells }
                }
                Op::IncrementCells { cube, .. } if !cube.starts_with('}') => {
                    return Err(Error::invalid(format!("cells of '{cube}' cannot be incremented inside a sandbox")));
                }
                other => other,
            });
        }
        self.inner.execute(out)
    }
    fn executor_for_cube(&self, cube: &str) -> Option<Arc<saltydb_core::executor::ShardExecutor>> {
        self.inner.executor_for_cube(cube)
    }
    fn read_cell(&self, model: &Model, cube: &Cube, coords: &[ElementId]) -> saltydb_core::Result<CellValue> {
        // The sandbox lies over the cube's cells: where they are not here,
        // the node that has them answers through its copy of the sandbox.
        if let Some(db) = self.inner.database().filter(|db| !db.serves_reads(cube)) {
            let base = self.inner.model();
            let sandbox =
                base.sandbox(&self.owner, &self.name).ok_or_else(|| Error::not_found("Sandbox", self.name.clone()))?;
            return Ok(db
                .read_remote_in_sandbox(cube, saltydb_core::places::Places::one(coords), sandbox)?
                .pop()
                .unwrap_or(CellValue::Number(0.0)));
        }
        model.read_cell(cube, coords)
    }
    fn database(&self) -> Option<&Arc<Database>> {
        self.inner.database()
    }
    fn sandbox(&self) -> Option<(String, String)> {
        Some((self.owner.clone(), self.name.clone()))
    }
}

fn dispatch_secured(db: &mut dyn Backend, svc: &Services, req: &Request) -> Reply {
    let format = QueryOptions::parse_query(req.query)
        .ok()
        .and_then(|(_, p)| p.get("$format").map(|f| f.to_ascii_lowercase().replace(' ', "")));
    let metadata_none = format.as_deref().map_or(req.conditions.plain, |f| f.contains("odata.metadata=none"));
    let compact = format.as_deref().is_some_and(|f| f.contains(&format!("{}.compact=v0", crate::compat::SCHEMA_ALIAS)));
    COMPACT_WRITTEN.with(|c| c.set(false));
    let mut reply = match with_compact(compact, || with_plain(metadata_none || compact, || dispatch_if(db, svc, req))) {
        Ok(r) | Err(r) => r,
    };
    // A single entity's tag is a header too.
    if reply.status < 300
        && !metadata_none
        && !compact
        && !reply.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("ETag"))
    {
        if let Some(tag) = tag_of(&reply) {
            reply.headers.push(("ETag", tag));
        }
    }
    // The compact format: values without their names.
    if compact && reply.status < 400 {
        // Large cell responses are written compact as they are streamed.
        if COMPACT_WRITTEN.with(|c| c.replace(false)) {
            if let Body::Stream(f) = &reply.body {
                let f = f.clone();
                reply.body = Body::Stream(Arc::new(move |w| with_compact(true, || with_plain(true, || f(w)))));
            }
            return reply;
        }
        // (The tree taken, not copied: peak memory audit 15.)
        let v = match std::mem::replace(&mut reply.body, Body::Empty) {
            Body::Json(v) => Some(v),
            Body::Stream(f) => match serde_json::from_slice(&with_plain(true, || Body::Stream(f.clone()).into_bytes()))
            {
                Ok(v) => Some(v),
                Err(_) => {
                    reply.body = Body::Stream(f);
                    None
                }
            },
            body => {
                reply.body = body;
                None
            }
        };
        if let Some(mut v) = v {
            strip_etags(&mut v);
            reply.body = Body::Json(compact_body(v));
        }
        return reply;
    }
    // `odata.metadata=none`: The reference server drops entity tags and ids but keeps
    // the context.
    if metadata_none {
        if reply.status < 400 && matches!(reply.body, Body::Json(_) | Body::Stream(_)) {
            reply.headers.retain(|(k, _)| !k.eq_ignore_ascii_case("Content-Type"));
            reply.headers.push((
                "Content-Type",
                "application/json; odata.metadata=none; odata.streaming=true; charset=utf-8".into(),
            ));
        }
        match &mut reply.body {
            Body::Json(v) => strip_etags(v),
            Body::Stream(f) => {
                let f = f.clone();
                reply.body = Body::Stream(Arc::new(move |w| with_plain(true, || f(w))));
            }
            _ => {}
        }
    }
    reply
}

/// A response in the compact format: an entity is the array of its values
/// in the order of its properties (an expanded entity or collection is an
/// array inside it), and the response is `{"@odata.context", "value"}`.
/// Of an element's attributes the format carries the caption alone.
fn compact_body(v: Value) -> Value {
    let Value::Object(mut m) = v else { return v };
    let mut out = Map::new();
    if let Some(ctx) = m.shift_remove("@odata.context") {
        out.insert("@odata.context".into(), ctx);
    }
    // A collection is `{"value": [...]}` and nothing else.
    let collection = m.keys().filter(|k| !k.contains('@')).eq(["value"]) && m.get("value").is_some_and(Value::is_array);
    let value = match collection {
        true => compact_value(m.remove("value").unwrap_or_default()),
        false => compact_value(Value::Object(m)),
    };
    out.insert("value".into(), value);
    Value::Object(out)
}

/// An entity (or a collection, or a value) in the compact format (see
/// `compact_body`).
pub(super) fn compact_value(v: Value) -> Value {
    match v {
        Value::Object(m) => Value::Array(
            m.into_iter()
                .filter(|(k, _)| !k.contains('@'))
                .map(|(k, v)| match (k.as_str(), v) {
                    ("Attributes", Value::Object(mut a)) => {
                        Value::Array(vec![a.remove("Caption").unwrap_or(Value::Null)])
                    }
                    (_, v) => compact_value(v),
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.into_iter().map(compact_value).collect()),
        other => other,
    }
}

pub(crate) fn strip_etags(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.shift_remove("@odata.etag");
            m.values_mut().for_each(strip_etags);
        }
        Value::Array(a) => a.iter_mut().for_each(strip_etags),
        _ => {}
    }
}

fn dispatch_inner(db: &mut dyn Backend, svc: &Services, req: &Request) -> R<Reply> {
    let mut reply = dispatch_resource(db, svc, req)?;
    // The number of a collection that was answered whole.
    if req.method == "GET" && req.path.ends_with("/$count") {
        if let Body::Json(v) = &reply.body {
            if let Some(items) = v.get("value").and_then(Value::as_array) {
                reply = Reply::new(200, Body::Text(items.len().to_string()));
            }
        }
    }
    Ok(reply)
}

fn dispatch_resource(db: &mut dyn Backend, svc: &Services, req: &Request) -> R<Reply> {
    let (opts, _params) = QueryOptions::parse_query(req.query).map_err(|e| bad_request(e.to_string()))?;
    // (A path with an empty segment, a double or a trailing slash, names
    // nothing, as on the reference server.)
    let inner = req.path.strip_prefix('/').unwrap_or(req.path);
    if inner.starts_with('/') || inner.contains("//") || (inner.ends_with('/') && inner.len() > 1) {
        return Err(bad_request(format!("The path '{}' is not valid.", req.path)));
    }
    // (Content the service does not give, as on the reference server; a
    // document's own content excepted.)
    if req.conditions.unacceptable && !req.path.trim_start_matches('/').to_ascii_lowercase().starts_with("contents") {
        return Err(bad_request("The content asked for in 'Accept' is not given."));
    }
    let mut path = req.path.trim_matches('/').to_string();
    if path.is_empty() {
        return Ok(Reply::json(200, service_document()));
    }
    if path == "$metadata" {
        return Ok(Reply::new(200, Body::Xml(crate::metadata::csdl())));
    }
    let count_only = path.ends_with("/$count");
    if count_only {
        path.truncate(path.len() - "/$count".len());
    }
    // Bound functions: `Elements/<alias>.subList()` and
    // `Cellsets('id')/<alias>.GetPartition(Begin=b,End=e)`.
    if let Some((head, last)) = path.rsplit_once('/') {
        let function = crate::compat::unqualify(last).filter(|f| f == "sublist()" || f.starts_with("getpartition("));
        if let Some(f) = function {
            let segs = parse_path(head).map_err(|e| bad_request(e.to_string()))?;
            let model = db.model();
            let target = resolve(&model, svc, &segs)?;
            return bound_function(&model, target, &f, req, &opts, &context_prefix(segs.len() + 1));
        }
    }
    let segs = parse_path(&path).map_err(|e| bad_request(e.to_string()))?;
    let prefix = context_prefix(segs.len());
    let call = Call {
        svc,
        method: req.method,
        segs: &segs,
        opts: &opts,
        body: req.body,
        upload: req.upload,
        prefix: &prefix,
        count_only,
    };
    // The cellsets the user holds (each is read by its id: its axes and
    // cells are not listed here).
    if let ("GET", [Segment { name, key: None }]) = (req.method, &segs[..]) {
        if name == "Cellsets" {
            let ids = svc.cellsets.ids_of(&svc.identity.user);
            if count_only {
                return Ok(Reply::new(200, Body::Text(ids.len().to_string())));
            }
            let value: Vec<Value> = ids.iter().map(|id| json!({ "ID": id })).collect();
            return Ok(Reply::json(
                200,
                json!({ "@odata.context": format!("{prefix}$metadata#Cellsets"), "value": value }),
            ));
        }
    }
    if crate::sessions::handles(&segs, req.method) {
        return crate::sessions::dispatch(&call);
    }
    if crate::threads::handles(&segs) {
        return crate::threads::dispatch(&call);
    }
    if crate::debug::handles(&segs) {
        return crate::debug::dispatch(db, &call);
    }
    if crate::chore::handles(&segs) {
        return crate::chore::dispatch(db, &call);
    }
    if crate::configuration::handles(&segs) {
        return crate::configuration::dispatch(&*db, &call);
    }
    if crate::sandbox::handles(&segs) {
        return crate::sandbox::dispatch(db, &call);
    }
    if crate::annotations::handles(&segs) {
        return crate::annotations::dispatch(db, &call);
    }
    if crate::process::handles(&segs) {
        return crate::process::dispatch(db, &call);
    }
    if crate::contents::handles(&segs) {
        return crate::contents::dispatch(db, &call);
    }
    if crate::logs::handles(&segs) {
        return crate::logs::dispatch(db, &call);
    }
    if crate::drill::handles(&segs) {
        return crate::drill::dispatch(db, &call);
    }
    let model = db.model();
    // `.../Elements('e')/$ref`: the entity's id, as on the reference server.
    if req.method == "GET" && segs.len() > 1 && segs.last().is_some_and(|s| s.name == "$ref" && s.key.is_none()) {
        let target = resolve(&model, svc, &segs[..segs.len() - 1])?;
        if let Target2::Entity(
            node @ (Node::Element(..) | Node::Subset(..) | Node::Hierarchy(..) | Node::Dimension(_) | Node::Cube(..)),
        ) = target
        {
            return Ok(Reply::json(
                200,
                json!({ "@odata.context": format!("{}$metadata#$ref", context_prefix(segs.len())), "@odata.id": node.entity_path() }),
            ));
        }
    }
    if req.method == "DELETE" {
        if let Some(reply) = delete_listed_element(db, svc, &model, &segs)? {
            return Ok(reply);
        }
    }
    let target = resolve(&model, svc, &segs)?;

    match (req.method, target) {
        // (A subset's elements carry the subset's tag, as on the reference server.)
        ("GET", Target2::Collection { parent: Some(subset @ Node::Subset(..)), name })
            if name == "Elements" && !count_only =>
        {
            let reply = get_collection(&model, Some(subset.clone()), &name, &call)?;
            Ok(with_etag(reply, &subset))
        }
        ("GET", Target2::Collection { parent, name }) => get_collection(&model, parent, &name, &call),
        ("GET", Target2::ViewAxis { view: ref view @ Node::View(ref c, ref v, _), axis }) if !count_only => {
            get_view_axis(&model, view, c, v, axis, &call)
        }
        ("GET", Target2::Property { of, path, value, raw }) if !count_only => Ok(match (value, raw) {
            (Value::Null, _) => Reply::no_content(),
            (Value::String(t), true) => Reply::new(200, Body::Text(t)),
            (value, true) => Reply::new(200, Body::Text(value.to_string())),
            (Value::Object(mut m), false) => {
                let mut v = Map::new();
                v.insert("@odata.context".into(), format!("{prefix}$metadata#{}/{path}", of.entity_path()).into());
                v.append(&mut m);
                Reply::json(200, Value::Object(v))
            }
            (value, false) => Reply::json(
                200,
                json!({ "@odata.context": format!("{prefix}$metadata#{}/{path}", of.entity_path()), "value": value }),
            ),
        }),
        ("GET", Target2::Entity(node)) if !count_only => get_entity(&model, node, &call),
        ("POST", Target2::Collection { parent, name }) => post_create(db, parent, &name, &call),
        // Cell updates: read as they come, not as a tree of the whole body.
        ("POST", Target2::Action { parent: Node::Cellset(cs), name })
            if crate::compat::unqualify(&name).as_deref() == Some("updatecells") =>
        {
            crate::mdx::update_cellset(db, svc, &cs, req.body)
        }
        ("POST", Target2::Action { parent: Node::Cube(cube, _), name }) if updates_cells(&name) => {
            update_cells(db, &model, &cube, &name, req.body)
        }
        // A bulk load of cells: a binary body, not JSON.
        ("POST", Target2::Action { parent: Node::Cube(cube, _), name })
            if name.eq_ignore_ascii_case("saltydb.LoadCells") =>
        {
            load_cells(db, &model, &cube, req.body)
        }
        // Elements and edges added to a hierarchy in bulk (a port creates a
        // dimension too large for one request in parts): `{"Elements":
        // [...], "Edges": [...]}` as in a hierarchy's definition.
        ("POST", Target2::Action { parent: Node::Hierarchy(d, h), name })
            if name.eq_ignore_ascii_case("saltydb.AddElements") =>
        {
            let body = parse_body(req.body)?;
            let mut ops = Vec::new();
            member_ops(d.name(), &h, &body, &mut ops)?;
            db.execute(ops)?;
            Ok(Reply::no_content())
        }
        // A user's application tokens: listed (no secrets), made (the token
        // shown once), revoked. The user's own, or anyone's for security admins.
        ("GET", Target2::Action { parent: Node::User(u, _), name })
            if name.eq_ignore_ascii_case("saltydb.ApiTokens") =>
        {
            api_tokens(&u, &call)
        }
        ("POST", Target2::Action { parent: Node::User(u, _), name })
            if name.eq_ignore_ascii_case("saltydb.CreateApiToken") =>
        {
            create_api_token(db, &u, &call)
        }
        ("POST", Target2::Action { parent: Node::User(u, _), name })
            if name.eq_ignore_ascii_case("saltydb.RevokeApiToken") =>
        {
            revoke_api_token(db, &u, &call)
        }
        ("POST", Target2::Action { parent, name }) => {
            let body = parse_body(req.body)?;
            action(db, svc, &model, &parent, &name, &body, &opts)
        }
        ("POST", Target2::RootAction(name)) if name.starts_with("saltydb.") => cluster_action(db, &name, &call),
        ("POST", Target2::RootAction(name)) => {
            let mut body = parse_body(req.body)?;
            crate::mdx::root_action(db, svc, &name, &mut body, &opts)
        }
        ("DELETE", Target2::Entity(Node::Cellset(cs))) => {
            svc.cellsets.remove(&cs.id);
            Ok(Reply::no_content())
        }
        ("DELETE", Target2::Entity(Node::Subset(d, h, s, SubsetOwner::Session))) => {
            svc.session_subsets.remove(&svc.session_key(), d.name(), hier(&d, &h).name(), &s.name);
            Ok(Reply::no_content())
        }
        ("DELETE", Target2::Entity(node)) => {
            // A public subset a view uses stays (the reference server's code 75).
            if let Node::Subset(d, h, s, SubsetOwner::Public) = &node {
                let used = |v: &saltydb_core::view::View| {
                    match &v.kind {
                    saltydb_core::view::ViewKind::Native(n) => n
                        .columns
                        .iter()
                        .chain(&n.rows)
                        .chain(n.titles.iter().map(|t| &t.axis))
                        .any(|a| {
                            NameKey::new(&a.dimension) == NameKey::new(d.name())
                                && NameKey::new(&a.hierarchy) == NameKey::new(hier(d, h).name())
                                && matches!(&a.subset, saltydb_core::view::SubsetRef::Named(x) if NameKey::new(x) == NameKey::new(&s.name))
                        }),
                    _ => false,
                }
                };
                if model.cubes().any(|c| model.views(c).iter().any(|v| used(v))) {
                    return Err(Reply::error(400, "75", format!("Subset \"{}\" is used by a view.", s.name)));
                }
            }
            db.execute(vec![delete_op(&node)?])?;
            Ok(Reply::no_content())
        }
        // `[{"Ordinal": n, "Value": v}, ...]`
        ("PATCH", Target2::Collection { parent: Some(Node::Cellset(cs)), name }) if name == "Cells" => {
            crate::mdx::patch_cellset(db, svc, &cs, crate::mdx::CellsetUpdates::Patch(req.body))
        }
        // One cell by its ordinal: `{"Value": v}`.
        ("PATCH", Target2::Entity(Node::Cell(cs, i))) => {
            let body = parse_body(req.body)?;
            let fields = body.as_object().ok_or_else(|| bad_request("a cell is patched with an object"))?;
            if let Some((k, _)) =
                fields.iter().find(|(k, _)| !matches!(k.as_str(), "Value" | "Ordinal" | "@odata.etag"))
            {
                let _ = k;
                return Err(bad_request("Invalid CellsetCell property encountered in payload."));
            }
            if fields.get("Ordinal").is_some_and(|o| o.as_u64() != Some(i as u64)) {
                return Err(bad_request("Invalid use of 'Ordinal' property."));
            }
            // (No value, or null, empties the cell.)
            let v = fields.get("Value").cloned().unwrap_or(Value::Null);
            crate::mdx::patch_cellset(
                db,
                svc,
                &cs,
                crate::mdx::CellsetUpdates::One(json!({ "Ordinal": i, "Value": v })),
            )
        }
        ("PATCH", Target2::Entity(node @ Node::Hierarchy(..))) => patch_hierarchy(db, &model, node, &call),
        ("PATCH", Target2::Entity(node)) => patch_entity(db, &model, node, &call),
        ("PUT", Target2::Collection { .. }) => {
            Err(bad_request("PUT cannot replace a collection: add or delete its members one at a time."))
        }
        // (A bad request on the reference server, not a method not allowed.)
        ("DELETE", Target2::Collection { .. }) => Err(bad_request("DELETE not allowed on a collection.")),
        ("GET", Target2::Action { name, .. }) => {
            Err(bad_request(format!("'{name}' is an action: it is called with POST.")))
        }
        (m, _) => Err(Reply::error(405, "278", format!("This resource does not take {m} requests."))),
    }
}

/// `DELETE` of the elements a subset lists: `Subsets('s')/Elements('e')`
/// (with `/$ref` or without) takes the element out of the subset, as on
/// the reference server, never out of its dimension; `Elements/$ref` takes
/// out all of them. A subset of an expression
/// is a list of its members from then on. `None`: not such a request.
fn delete_listed_element(db: &mut dyn Backend, svc: &Services, model: &Model, segs: &[Segment]) -> R<Option<Reply>> {
    let by_ref = segs.last().is_some_and(|s| s.name == "$ref" && s.key.is_none());
    let segs = &segs[..segs.len() - usize::from(by_ref)];
    let Some((last, parent)) = segs.split_last() else { return Ok(None) };
    if !last.name.eq_ignore_ascii_case("Elements") || parent.is_empty() {
        return Ok(None);
    }
    let Target2::Entity(of) = resolve(model, svc, parent)? else { return Ok(None) };
    let (d, h, s, owner) = match of {
        Node::Subset(d, h, s, owner @ (SubsetOwner::Public | SubsetOwner::Private)) => (d, h, s, owner),
        Node::Hierarchy(..) if !by_ref => return Ok(None),
        // (An element is deleted from its hierarchy alone.)
        _ => return Err(Reply::error(405, "278", "This resource does not take DELETE requests.")),
    };
    let hh = hier(&d, &h);
    let listed: Vec<String> = match &s.expression {
        None => s.elements.clone(),
        Some(e) => saltydb_core::mdx::execute_set(model, e, Default::default(), &saltydb_core::mdx::AllowAll)?
            .tuples
            .iter()
            .filter_map(|t| t.first().map(|m| m.name.to_string()))
            .collect(),
    };
    let named = |name: &str| -> R<saltydb_core::ElementId> {
        d.lookup_in(hh, name).map_err(|_| Reply::from(Error::not_found("Element", name.to_string())))
    };
    let out = match &last.key {
        Some(Key::Single(name)) => Some(named(name)?),
        Some(_) => return Err(bad_request("an element is named by its name")),
        None if !by_ref => return Ok(None),
        // (`?$id=` too: the reference server takes them all out then.)
        None => None,
    };
    let elements: Vec<String> = match out {
        None => Vec::new(),
        Some(id) => {
            let kept: Vec<String> = listed.iter().filter(|e| d.lookup_in(hh, e).ok() != Some(id)).cloned().collect();
            if kept.len() == listed.len() {
                return Err(Error::not_found("Element", d.element_name(id).to_string()).into());
            }
            kept
        }
    };
    let (dimension, hierarchy, name) = (d.name().to_string(), hh.name().to_string(), s.name.clone());
    // A static subset: the element (or all of them) taken out of the subset
    // as the catalog holds it when the change lands. (The list made here,
    // from this node's copy, dropped what others added meanwhile.) A
    // dynamic one becomes the list of what it holds here, less the element.
    if s.expression.is_none() {
        let elements = out.map(|id| vec![d.element_name(id).to_string()]);
        db.execute(vec![match owner {
            SubsetOwner::Private => {
                Op::RemovePrivateSubsetElements { user: principal().user.clone(), dimension, hierarchy, name, elements }
            }
            _ => Op::RemoveSubsetElements { dimension, hierarchy, name, elements, at: None },
        }])?;
        return Ok(Some(Reply::no_content()));
    }
    db.execute(match owner {
        SubsetOwner::Private => {
            let user = principal().user.clone();
            vec![
                Op::DeletePrivateSubset {
                    user: user.clone(),
                    dimension: dimension.clone(),
                    hierarchy: hierarchy.clone(),
                    name: name.clone(),
                },
                Op::CreatePrivateSubset { user, dimension, hierarchy, name, expression: None, elements },
            ]
        }
        _ => vec![
            Op::DeleteSubset { dimension: dimension.clone(), hierarchy: hierarchy.clone(), name: name.clone() },
            Op::CreateSubset { dimension, hierarchy, name, expression: None, elements },
        ],
    })?;
    Ok(Some(Reply::no_content()))
}

/// A collection read: counted, streamed, or a page of it.
fn get_collection(model: &Arc<Model>, parent: Option<Node>, name: &str, call: &Call<'_>) -> R<Reply> {
    let Call { opts, prefix, count_only, .. } = *call;
    if count_only {
        // A hierarchy's elements are counted without listing them.
        if let (Some(Node::Hierarchy(d, h)), None) = (&parent, &opts.filter) {
            if name.eq_ignore_ascii_case("elements") {
                let p = principal();
                let n = hier(d, h)
                    .members()
                    .filter(|id| p.element_allows(model, d.name(), *id, saltydb_core::security::Level::Read))
                    .count();
                return Ok(Reply::new(200, Body::Text(n.to_string())));
            }
        }
        let (_, n) = collection_iter(model, &parent, name).pick(model, opts, Some(0), true)?;
        return Ok(Reply::new(200, Body::Text(n.to_string())));
    }
    let ctx = format!(
        "{prefix}$metadata#{}{}",
        collection_context_path(&parent, name),
        select_expand_context(collection_type(&parent, name), opts, 0)
    );
    if let Some(Node::Cellset(cs)) = &parent {
        if let Some(reply) = stream_cell_collection(model, cs, opts, ctx.clone()) {
            return Ok(reply);
        }
    }
    let count = if parent.is_some() { wants_count(opts) } else { wants_root_count(opts) };
    // A first page of a hierarchy's elements, as they are: only
    // that page's elements are listed.
    let page = match (&parent, opts.top) {
        (Some(Node::Hierarchy(d, h)), Some(top))
            if name.eq_ignore_ascii_case("elements") && !count && opts.filter.is_none() && opts.orderby.is_empty() =>
        {
            let p = principal();
            let shared: Arc<str> = h.as_str().into();
            Some(
                hier(d, h)
                    .members()
                    .filter(|id| p.element_allows(model, d.name(), *id, saltydb_core::security::Level::Read))
                    .take(opts.skip.unwrap_or(0).saturating_add(top))
                    .map(|id| Node::Element(d.clone(), shared.clone(), id))
                    .collect::<Vec<_>>(),
            )
        }
        _ => None,
    };
    let (items, total) = match page {
        Some(items) => {
            let n = items.len();
            (items, n)
        }
        // (Only the page is kept; without a count, it stops the filter
        // once it is full.)
        None => collection_iter(model, &parent, name).pick(model, opts, page_end(opts), count)?,
    };
    // A selected property is checked against the kind of entity listed: on
    // the first of what is answered (listing the whole collection for its
    // first made a page of a large hierarchy cost the hierarchy), and on
    // the collection's first where a filter leaves nothing.
    if opts.select.is_some() {
        match items.first() {
            Some(first) => check_select(first, opts)?,
            None => {
                if let Some(first) = collection_iter(model, &parent, name).first() {
                    check_select(&first, opts)?;
                }
            }
        }
    }
    let mut out = Map::new();
    out.insert("@odata.context".into(), ctx.into());
    if count {
        out.insert("@odata.count".into(), total.into());
    }
    let shown = items.len().saturating_sub(opts.skip.unwrap_or(0)).min(opts.top.unwrap_or(usize::MAX));
    let reply = if written_as_sent(model, &items, shown, opts) || list_written_as_sent(&items, opts) {
        stream_items(model, items, opts, Value::Object(out))?
    } else {
        out.insert("value".into(), Value::Array(render_filtered(model, &items, opts)?));
        Reply::json(200, Value::Object(out))
    };
    // The reference server tags element collections with their hierarchy's entity tag.
    Ok(match &parent {
        Some(Node::Hierarchy(d, h)) if name == "Elements" => with_etag(reply, &Node::Hierarchy(d.clone(), h.clone())),
        Some(Node::Element(d, h, _)) => with_etag(reply, &Node::Hierarchy(d.clone(), h.to_string())),
        _ => reply,
    })
}

/// A native view's axis, with its subsets or selections expanded.
fn get_view_axis(
    model: &Arc<Model>,
    view: &Node,
    c: &Arc<Cube>,
    v: &saltydb_core::view::View,
    axis: &'static str,
    call: &Call<'_>,
) -> R<Reply> {
    let Call { opts, prefix, .. } = *call;
    let saltydb_core::view::ViewKind::Native(n) = &v.kind else {
        return Err(unresolved(axis, "MDXView"));
    };
    let mut navs = Vec::new();
    for item in &opts.expand {
        let nav = match item.property.to_ascii_lowercase().as_str() {
            "subset" => "Subset",
            "selected" if axis == "Titles" => "Selected",
            _ => return Err(bad_request(format!("'{}' is not a navigation property", item.property))),
        };
        navs.push(AxisExpand { axis, nav, options: item.options.clone(), typed: false });
    }
    let navs: Vec<&AxisExpand> = navs.iter().collect();
    let values = axis_entries(model, c, v, n, axis, &navs)?;
    Ok(Reply::json(
        200,
        json!({
            "@odata.context": format!("{prefix}$metadata#{}/{axis}", view.entity_path()),
            "value": values,
        }),
    ))
}

/// An entity read.
/// A selected property that the entity does not have is an error, as on the
/// reference server (asked of the entities of the model's own kinds).
fn check_select(node: &Node, opts: &QueryOptions) -> R<()> {
    let Some(select) = &opts.select else { return Ok(()) };
    if !matches!(
        node,
        Node::Dimension(_)
            | Node::Hierarchy(..)
            | Node::Element(..)
            | Node::Edge(..)
            | Node::ElementAttribute(..)
            | Node::Subset(..)
            | Node::Cube(..)
    ) {
        return Ok(());
    }
    let props = node.props();
    for s in select {
        let head = s.split('/').next().unwrap_or(s);
        if head == "*" || head.starts_with('@') || head.contains('.') || head == "$ref" {
            continue;
        }
        let known = props.keys().any(|k| k.eq_ignore_ascii_case(head))
            || node.nav_props().iter().any(|n| n.eq_ignore_ascii_case(head));
        if !known {
            return Err(bad_request(format!("\"{head}\" is not a valid property of type \"{}\".", node.type_name())));
        }
    }
    Ok(())
}

fn get_entity(model: &Arc<Model>, node: Node, call: &Call<'_>) -> R<Reply> {
    let Call { opts, prefix, .. } = *call;
    check_select(&node, opts)?;
    let ctx_type = match &node {
        Node::View(..) => "NativeView",
        n => n.type_name(),
    };
    let ctx = format!("{prefix}$metadata#{}{}/$entity", node.context_path(), select_expand_context(ctx_type, opts, 0));
    if let Node::Cellset(cs) = &node {
        if let Some(reply) = stream_cellset(model, cs, opts, ctx.clone(), 200)? {
            return Ok(reply);
        }
    } else if !opts.expand.is_empty() {
        if let Some(reply) = stream_entity(model, &node, opts, ctx.clone())? {
            return Ok(with_etag(reply, &node));
        }
    }
    let mut v = render_entity(model, &node, opts)?;
    prepend_context(&mut v, ctx);
    Ok(with_etag(Reply::json(200, v), &node))
}

/// An entity created in a collection, answered with what was made.
fn post_create(db: &mut dyn Backend, parent: Option<Node>, name: &str, call: &Call<'_>) -> R<Reply> {
    let Call { prefix, body, .. } = *call;
    let body = parse_body(body)?;
    let created = create(db, parent.as_ref(), name, &body)?;
    let model = db.model();
    let node = match &parent {
        None => root_key(&model, name, &Key::Single(created))?,
        Some(p) => refresh(&model, p)?.nav_key(&model, name, &created_key(name, &created))?,
    };
    let mut v = render_entity(&model, &node, &QueryOptions::default())?;
    prepend_context(&mut v, format!("{prefix}$metadata#{}/$entity", node.context_path()));
    let reply = with_etag(Reply::json(201, v), &node);
    Ok(reply.with_header("Location", format!("{prefix}{}", node.entity_path())))
}

/// A user's application tokens, without their secrets: the user's own, or
/// anyone's for security administrators.
fn api_tokens(u: &saltydb_core::security::UserInfo, call: &Call<'_>) -> R<Reply> {
    let prefix = call.prefix;
    let p = principal();
    if !u.name.eq_ignore_ascii_case(&p.user) && !p.can_manage_security() {
        return Err(denied("63", "ObjectSecurityNoAdminRights").into());
    }
    let value: Vec<Value> = u.tokens.iter().map(|t| api_token_json(&u.name, t)).collect();
    Ok(Reply::json(
        200,
        json!({ "@odata.context": format!("{prefix}$metadata#Collection(saltydb.ApiToken)"), "value": value }),
    ))
}

/// A new application token for a user; its secret is shown this once.
fn create_api_token(db: &mut dyn Backend, u: &saltydb_core::security::UserInfo, call: &Call<'_>) -> R<Reply> {
    let Call { prefix, body, .. } = *call;
    let body = parse_body(body)?;
    let token_name =
        body.get("Name").and_then(Value::as_str).ok_or_else(|| bad_request("'Name' is required"))?.trim().to_string();
    let days = match body.get("ExpiresInDays") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64().filter(|d| *d > 0.0).ok_or_else(|| bad_request("'ExpiresInDays' must be a positive number"))?,
        ),
    };
    let (secret, record) = crate::auth::new_api_token(&token_name, days);
    db.execute(vec![Op::CreateApiToken { user: u.name.clone(), token: record.clone() }])?;
    let mut v = api_token_json(&u.name, &record);
    v["Token"] = json!(secret);
    prepend_context(&mut v, format!("{prefix}$metadata#saltydb.ApiToken"));
    Ok(Reply::json(201, v))
}

/// A user's application token revoked.
fn revoke_api_token(db: &mut dyn Backend, u: &saltydb_core::security::UserInfo, call: &Call<'_>) -> R<Reply> {
    let body = call.body;
    let body = parse_body(body)?;
    let id = body.get("ID").and_then(Value::as_str).ok_or_else(|| bad_request("'ID' is required"))?;
    db.execute(vec![Op::DeleteApiToken { user: u.name.clone(), id: id.to_string() }])?;
    Ok(Reply::no_content())
}

/// Who may do what, for a periodic review of access (regulatory R18):
/// every user with its groups and administrator roles and the rights they
/// give on each cube, dimension, process and chore (those without a right
/// are left out), and where rights are set finer than that (per element,
/// per cell). For administrators and security administrators.
fn access_review(model: &Model) -> R<Reply> {
    use saltydb_core::security::{self, Level, Principal};
    let p = principal();
    if !(p.admin || p.can_manage_security()) {
        return Err(denied("63", "ObjectSecurityNoAdminRights").into());
    }
    let level = |l: Level| match l {
        Level::None => None,
        Level::Read => Some("READ"),
        Level::Write => Some("WRITE"),
        Level::Reserve => Some("RESERVE"),
        Level::Lock => Some("LOCK"),
        Level::Admin => Some("ADMIN"),
    };
    let rights = |names: Vec<&str>, of: &dyn Fn(&str) -> Level| -> Value {
        let held: Map<String, Value> =
            names.into_iter().filter_map(|n| level(of(n)).map(|l| (n.to_string(), l.into()))).collect();
        Value::Object(held)
    };
    let model_objects = |n: &&str| !n.starts_with('}');
    let users: Vec<Value> = model
        .users()
        .map(|u| {
            let who = Principal::for_user(model, &u.name).unwrap_or_else(|| Principal::new(u.name.clone(), Vec::new(), false));
            let roles: Vec<&str> =
                security::DEFAULT_GROUPS.iter().copied().filter(|g| who.groups.iter().any(|x| x.eq_ignore_ascii_case(g))).collect();
            json!({
                "Name": u.name,
                "Enabled": u.enabled,
                "Groups": who.groups,
                "Roles": roles,
                "ApplicationTokens": u.tokens.len(),
                "LastActive": iso_ms(u.last_active_ms),
                "PasswordSet": u.password_set_ms.map(iso_ms),
                "Cubes": rights(model.cubes().map(|c| c.name()).filter(model_objects).collect(), &|n| who.cube_level(model, n)),
                "Dimensions": rights(model.dimensions().map(|d| d.name()).filter(model_objects).collect(), &|n| who.dimension_level(model, n)),
                "Processes": rights(model.processes().map(|x| x.name.as_str()).collect(), &|n| who.process_level(model, n)),
                "Chores": rights(model.chores().map(|x| x.name.as_str()).collect(), &|n| who.chore_level(model, n)),
            })
        })
        .collect();
    let finer = |prefix: &str| -> Vec<String> {
        model.cubes().filter_map(|c| c.name().strip_prefix(prefix).map(str::to_string)).collect()
    };
    Ok(Reply::json(
        200,
        json!({
            "@odata.context": "$metadata#saltydb.AccessReview",
            "Users": users,
            "ElementSecurity": finer(security::ELEMENT_SECURITY_PREFIX),
            "CellSecurity": finer(security::CELL_SECURITY_PREFIX),
        }),
    ))
}

/// `saltydb.ForgetUser` (`{"Name": "..."}`): a deleted user's name replaced
/// by a stand-in made for the occasion (`erased-` and ten random hex
/// digits, kept nowhere with the name) in the audit log, whose chain is made
/// again, in the event log's files the server no longer writes to, and as
/// the author of annotations. The write-ahead log segments that still name
/// the user go with the next checkpoint (`saltydb.PurgeDeleted` takes one
/// at once).
fn forget_user(db: &mut dyn Backend, svc: &Services, body: &Value) -> R<Reply> {
    use saltydb_core::NameKey;
    let name = body
        .get("Name")
        .and_then(Value::as_str)
        .filter(|n| !n.trim().is_empty())
        .ok_or_else(|| bad_request("'Name' is required"))?;
    // (Each node keeps logs of its own.)
    if svc.cluster.is_some() {
        return Err(bad_request("not on a cluster: a name is forgotten on a single server"));
    }
    let database = db.database().ok_or_else(|| bad_request("not inside a transaction"))?.clone();
    if database.model().user(name).is_some() {
        return Err(bad_request(format!("'{name}' is a user: delete the user first")));
    }
    let stand_in = {
        use ring::rand::SecureRandom;
        let mut bytes = [0u8; 5];
        ring::rand::SystemRandom::new().fill(&mut bytes).map_err(|_| bad_request("no random numbers"))?;
        format!("erased-{}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>())
    };
    let key = NameKey::new(name);
    let is = |n: &str| NameKey::new(n) == key;
    let mut annotations = 0;
    for a in database.model().annotations().iter() {
        if !(is(&a.creator) || a.updated_by.as_deref().is_some_and(is)) {
            continue;
        }
        let mut a = (**a).clone();
        if is(&a.creator) {
            a.creator.clone_from(&stand_in);
        }
        if a.updated_by.as_deref().is_some_and(is) {
            a.updated_by = Some(stand_in.clone());
        }
        // (One whose cell is gone stays as it is, and is not counted.)
        if Database::execute(&database, vec![Op::SetAnnotation { annotation: a }]).is_ok() {
            annotations += 1;
        }
    }
    let (entries, from) = database.rewrite_audit_log(|e| {
        let mut hit = false;
        if is(&e.user) {
            e.user.clone_from(&stand_in);
            hit = true;
        }
        // The object name only where it names a user (a user's entries, a
        // refused request's path): a cube, dimension or process of the same
        // name keeps its own.
        let names_user = matches!(e.object_type.as_str(), "User" | "Request");
        let texts = if names_user { vec![&mut e.object_name, &mut e.description] } else { vec![&mut e.description] };
        for text in texts {
            if let Some(new) = saltydb_core::audit::replace_name(text, name, &stand_in) {
                *text = new;
                hit = true;
            }
        }
        hit
    })?;
    let (lines, left) = crate::logs::forget_name(name, &stand_in)
        .map_err(|e| Reply::error(500, "500", format!("the event log: {e}")))?;
    let chain = from.map_or(String::new(), |id| format!(" (its chain made again from entry {id})"));
    database.audit_event(
        &principal().user,
        "User",
        &stand_in,
        format!(
            "A deleted user's name replaced by {stand_in}: {entries} audit log entries{chain}, {lines} event log lines, {annotations} annotations"
        ),
    );
    Ok(Reply::json(
        200,
        json!({
            "@odata.context": "$metadata#saltydb.ForgetUser",
            "StandIn": stand_in,
            "AuditLogEntries": entries,
            "ChainFrom": from,
            "EventLogLines": lines,
            "EventLogLeft": left.map(|p| p.display().to_string()),
            "Annotations": annotations,
        }),
    ))
}

/// The cluster: its status for operations administrators; its membership
/// and where cubes lie for full administrators only.
fn cluster_action(db: &mut dyn Backend, name: &str, call: &Call<'_>) -> R<Reply> {
    let Call { svc, body, .. } = *call;
    if name == "saltydb.accessreview" {
        return access_review(&db.model());
    }
    // Membership and where cubes lie (`{"Id": "d", "Address":
    // "host:port"}` / `{"Id": "d"}`) for full administrators only.
    let p = principal();
    let allowed = if name == "saltydb.clusterstatus" { p.can_operate() } else { p.admin };
    if !allowed {
        return Err(denied("63", "ObjectSecurityNoAdminRights").into());
    }
    // (The cluster's status is read, not changed.)
    if name != "saltydb.clusterstatus" && !signed_in_lately(&*db, svc) {
        return Err(sign_in_again("This action").into());
    }
    let body = parse_body(body)?;
    if name == "saltydb.forgetuser" {
        return forget_user(db, svc, &body);
    }
    if name == "saltydb.backup" || name == "saltydb.purgedeleted" {
        // (A cluster node is brought back by joining again; its consensus
        // logs hold what a checkpoint here does not reach.)
        if svc.cluster.is_some() {
            return Err(bad_request("not on a cluster: a backup and a purge are taken on a single server"));
        }
        let database = db.database().ok_or_else(|| bad_request("not inside a transaction"))?.clone();
        if name == "saltydb.backup" {
            let r = database.backup()?;
            return Ok(Reply::json(
                200,
                json!({
                    "@odata.context": "$metadata#saltydb.Backup",
                    "Path": r.path.display().to_string(),
                    "Position": r.lsn,
                    "Files": r.files,
                    "Bytes": r.bytes,
                    "ElapsedMs": r.elapsed_ms,
                }),
            ));
        }
        let r = database.purge_deleted()?;
        let left: Vec<String> = r.left.iter().map(|p| p.display().to_string()).collect();
        return Ok(Reply::json(
            200,
            json!({
                "@odata.context": "$metadata#saltydb.Purge",
                "Position": r.lsn,
                "Cubes": r.cubes,
                "Removed": r.removed,
                "Left": left,
                "ElapsedMs": r.elapsed_ms,
            }),
        ));
    }
    if name == "saltydb.rebalance" {
        // `{"Apply": true}` moves cubes; without it, the plan alone.
        let database = db.database().ok_or_else(|| bad_request("not inside a transaction"))?.clone();
        let apply = body.get("Apply").and_then(Value::as_bool).unwrap_or(false);
        // (Planned from where the cubes are, not from where they were.)
        if let Some(cluster) = &svc.cluster {
            cluster.catch_up_catalog(&database);
        }
        let moves = database.rebalance(apply)?;
        let value: Vec<Value> =
            moves.iter().map(|m| json!({ "Cube": m.cube, "From": m.from, "To": m.to, "Cells": m.cells })).collect();
        return Ok(Reply::json(
            200,
            json!({ "@odata.context": "$metadata#Collection(saltydb.CubeMove)", "Applied": apply, "value": value }),
        ));
    }
    let cluster = svc.cluster.as_ref().ok_or_else(|| bad_request("this server is not part of a cluster"))?;
    if name == "saltydb.clusterstatus" {
        // The nodes, and who leads the catalog and each shard, as
        // the node asked knows it.
        let mut v = cluster.status(&svc.database);
        prepend_context(&mut v, "$metadata#saltydb.ClusterStatus".to_string());
        return Ok(Reply::json(200, v));
    }
    let id = body.get("Id").and_then(Value::as_str).ok_or_else(|| bad_request("'Id' is required"))?;
    match name {
        "saltydb.addnode" => {
            let address =
                body.get("Address").and_then(Value::as_str).ok_or_else(|| bad_request("'Address' is required"))?;
            cluster.add_node(id, address)?;
        }
        _ => cluster.remove_node(id)?,
    }
    Ok(Reply::no_content())
}

/// A hierarchy changed.
fn patch_hierarchy(db: &mut dyn Backend, model: &Arc<Model>, node: Node, call: &Call<'_>) -> R<Reply> {
    let Call { prefix, body, .. } = *call;
    // The reference server answers with the hierarchy as it was before the change,
    // with Structure 0.
    let body = parse_body(body)?;
    let mut v = render_entity(model, &node, &QueryOptions::default())?;
    if let Some(m) = v.as_object_mut() {
        if m.contains_key("Structure") {
            m.insert("Structure".into(), 0.into());
        }
    }
    db.execute(patch_ops(model, &node, &body, earlier_kept(&*db))?)?;
    prepend_context(&mut v, format!("{prefix}$metadata#{}/$entity", node.context_path()));
    Ok(Reply::json(200, v))
}

/// An entity changed, answered with the entity as it now is.
fn patch_entity(db: &mut dyn Backend, model: &Arc<Model>, node: Node, call: &Call<'_>) -> R<Reply> {
    let Call { svc, segs, prefix, body, .. } = *call;
    let mut body = parse_body(body)?;
    // (Never a property of the user: taken out before the change.)
    let current = body.as_object_mut().and_then(|m| m.remove("CurrentPassword"));
    if let (Node::User(u, _), Some(pw)) = (&node, body.get("Password").and_then(Value::as_str)) {
        // (Hashed once, by the change itself.)
        password_allowed(&*db, Some(u), pw)?;
        // A change of one's own password gives the current one, where that
        // is asked for (`Security.PasswordChangeNeedsCurrent`).
        let asked = db.database().is_some_and(|d| d.config().security.password_change_needs_current);
        if asked && u.name.eq_ignore_ascii_case(&svc.identity.user) {
            let given = current.as_ref().and_then(Value::as_str);
            if !given.is_some_and(|c| crate::auth::is_password_of(model, &u.name, c)) {
                return Err(Reply::error(403, "278", "Give your current password ('CurrentPassword') to change it."));
            }
        }
    }
    db.execute(patch_ops(model, &node, &body, earlier_kept(&*db))?)?;
    // The reference server answers a PATCH with the updated entity.
    let model = db.model();
    // (A user's other sessions end with a change of their password; the
    // session that changed it goes on.)
    if let (Node::User(u, _), Some(_), Some(sessions), Some(token)) =
        (&node, body.get("Password"), &svc.sessions, &svc.session)
    {
        if u.name.eq_ignore_ascii_case(&svc.identity.user) {
            sessions.pin_password(token, &model);
        }
    }
    let node = match (&segs[..segs.len() - 1], segs.last()) {
        (parent_segs, Some(Segment { name, key: Some(k) })) if !parent_segs.is_empty() => {
            match resolve(&model, svc, parent_segs)? {
                Target2::Entity(p) => p.nav_key(&model, name, k)?,
                _ => node,
            }
        }
        _ => refresh(&model, &node)?,
    };
    let mut v = render_entity(&model, &node, &QueryOptions::default())?;
    prepend_context(&mut v, format!("{prefix}$metadata#{}/$entity", node.context_path()));
    Ok(Reply::json(200, v))
}

/// The functions bound to a collection of elements and to a cellset.
fn bound_function(
    model: &Model,
    target: Target2,
    f: &str,
    req: &Request,
    opts: &QueryOptions,
    prefix: &str,
) -> R<Reply> {
    match target {
        // `{"Keys": [...]}`: the named elements in that order; one that is
        // not there (or may not be read) is a null in its place.
        Target2::Collection { parent: Some(parent @ Node::Hierarchy(..)), name }
            if f == "sublist()" && name == "Elements" =>
        {
            let body = parse_body(req.body)?;
            let keys = body.get("Keys").and_then(Value::as_array).ok_or_else(|| bad_request("'Keys' is required"))?;
            let mut value = Vec::with_capacity(keys.len());
            for k in keys {
                let node = k.as_str().and_then(|k| parent.nav_key(model, "Elements", &Key::Single(k.to_string())).ok());
                value.push(match node {
                    Some(n) => render_entity(model, &n, opts)?,
                    None => Value::Null,
                });
            }
            let ctx = format!(
                "{prefix}$metadata#{}{}",
                parent.nav_collection_path("Elements"),
                select_expand_context("Element", opts, 0)
            );
            Ok(Reply::json(200, json!({ "@odata.context": ctx, "value": value })))
        }
        // The cells of the box between two cells (its corners), in the
        // order of their ordinals.
        Target2::Entity(Node::Cellset(cs)) if f.starts_with("getpartition(") => {
            let args = f.strip_prefix("getpartition(").and_then(|a| a.strip_suffix(')')).unwrap_or_default();
            let arg = |name: &str| {
                args.split(',')
                    .filter_map(|a| a.split_once('='))
                    .find(|(k, _)| k.trim() == name)
                    .and_then(|(_, v)| v.trim().parse::<usize>().ok())
            };
            let (Some(begin), Some(end)) = (arg("begin"), arg("end")) else {
                return Err(bad_request("GetPartition takes the ordinals of two cells: Begin and End."));
            };
            let sizes: Vec<usize> = cs.axes.iter().map(|a| a.tuples.len().max(1)).collect();
            let total = cs.cells.read().len();
            if begin >= total || end >= total {
                return Err(bad_request("GetPartition: Begin and End must be ordinals of cells of the cellset."));
            }
            let cells = cells::CellBox::between(&sizes, begin, end);
            let ctx =
                format!("{prefix}$metadata#Cellsets{}/Cells{}", key(&cs.id), select_expand_context("Cell", opts, 0));
            if !opts.expand.is_empty() {
                let value = (0..cells.len())
                    .map(|k| render_entity(model, &Node::Cell(cs.clone(), cells.ordinal(k)), opts))
                    .collect::<R<Vec<Value>>>()?;
                return Ok(Reply::json(200, json!({ "@odata.context": ctx, "value": value })));
            }
            // Written straight from the cells.
            if compact_format() {
                COMPACT_WRITTEN.with(|c| c.set(true));
            }
            let head = serde_json::to_vec(&json!({ "@odata.context": ctx }))
                .map_err(|e| Reply::error(500, "500", e.to_string()))?;
            let (cs, opts, model) = (cs.clone(), opts.clone(), model.clone());
            let write = move |w: &mut dyn std::io::Write| -> std::io::Result<()> {
                w.write_all(&head[..head.len() - 1])?;
                w.write_all(b",\"value\":[")?;
                write_cells_picked(w, &model, &cs, &opts, 0, cells.len(), Some(cells::Pick::Within(&cells)))?;
                w.write_all(b"]}")
            };
            Ok(Reply::new(200, Body::Stream(Arc::new(write))))
        }
        _ => Err(bad_request(format!("'{f}' is not a function of this resource."))),
    }
}

/// Adds the entity's `ETag` header (the reference server sends it for single entities).
fn with_etag(reply: Reply, node: &Node) -> Reply {
    match node.etag(&node.props()) {
        Some(tag) => reply.with_header("ETag", tag),
        None => reply,
    }
}

pub(crate) fn prepend_context(v: &mut Value, ctx: String) {
    if let Value::Object(m) = v {
        prepend_context_map(m, ctx);
    }
}

/// Puts `@odata.context` first among an entity's properties.
pub(crate) fn prepend_context_map(m: &mut Map<String, Value>, ctx: String) {
    let old = std::mem::take(m);
    m.insert("@odata.context".into(), ctx.into());
    m.extend(old);
}

/// An entity's properties as `$select` wants them (all of them without
/// one, or with `*`): annotations stay, and `id`, when given, is the
/// entity's `@odata.id` where its key (`Name`) is not selected.
pub(crate) fn select_props(m: Map<String, Value>, select: Option<&[String]>, id: Option<String>) -> Map<String, Value> {
    let Some(sel) = select.filter(|s| !s.iter().any(|x| x == "*")) else { return m };
    let mut out = Map::new();
    if let Some(id) = id.filter(|_| !sel.iter().any(|s| s.eq_ignore_ascii_case("Name"))) {
        out.insert("@odata.id".into(), id.into());
    }
    for (k, v) in m {
        if k.starts_with('@') || sel.iter().any(|s| s.eq_ignore_ascii_case(&k)) {
            out.insert(k, v);
        }
    }
    out
}

/// Milliseconds since the Unix epoch.
pub(crate) use saltydb_core::time::now_ms;

/// Key used to re-find an entity created under a parent. Edges encode the
/// pair as `parent\u{0}child`.
fn created_key(name: &str, created: &str) -> Key {
    if name.eq_ignore_ascii_case("edges") {
        let (p, c) = created.split_once('\u{0}').unwrap_or((created, ""));
        Key::Named(vec![("ParentName".into(), p.into()), ("ComponentName".into(), c.into())])
    } else {
        Key::Single(created.to_string())
    }
}

/// Re-resolves a node against a newer model snapshot.
fn refresh(model: &Model, node: &Node) -> R<Node> {
    Ok(match node {
        Node::Dimension(d) => Node::Dimension(model.dimension(d.name())?.clone()),
        Node::Hierarchy(d, h) => Node::Hierarchy(model.dimension(d.name())?.clone(), h.clone()),
        Node::Cube(c, _) => cube_node(model, model.cube(c.name())?),
        Node::View(c, v, private) => {
            let c = model.cube(c.name())?.clone();
            let v =
                if *private { model.private_view(&principal().user, &c, &v.name)? } else { model.view(&c, &v.name)? };
            Node::View(c, v, *private)
        }
        Node::User(u, _) => {
            user_node(model, &u.name).ok_or_else(|| Reply::from(Error::not_found("User", u.name.clone())))?
        }
        other => other.clone(),
    })
}

fn service_document() -> Value {
    crate::metadata::service_document()
}

/// A request's JSON body (an empty one is an empty object).
pub(crate) fn parse_body(body: &[u8]) -> R<Value> {
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_slice(body).map_err(|e| Reply::error(400, "248", format!("Invalid JSON: {e}")))
}

/// A JSON body read for a list in it that may be long (the cells of a
/// write), without a tree of the whole body: each element of the list is
/// handed over as a tree of its own as it is read (see [`read_list`]).
pub(crate) enum Listed {
    /// The body is an object: the list under the key was there (an array).
    Under,
    /// The body is an array: it was the list.
    Whole,
    /// Anything else, as a tree (an object whose key holds no array has
    /// the key's value in it; one without the key, the whole object).
    Other(Value),
}

/// What [`read_list`] hands over: a list begins (`None`: from here on the
/// elements are of this list, any before it no longer count; a key given
/// twice counts the last time, as a tree of the body did), or its next
/// element.
pub(crate) type ListEvent = Option<Value>;

/// Reads a JSON body for the list under `key` of its top object (or the
/// body itself when it is an array and `whole` allows that; no key: the
/// body as an array only), handing each
/// element to `each` as it is read: a body of a million cells is not held
/// as a tree of 15 to 20 times its bytes. Strict JSON, as [`parse_body`]:
/// a body that is not JSON is refused as such whatever `each` said; the
/// first error `each` gives is returned otherwise, and `each` is not called
/// after it (the rest is still read). Other values are read as trees and
/// let go of.
pub(crate) fn read_list(
    body: &[u8],
    key: Option<&str>,
    whole: bool,
    mut each: impl FnMut(ListEvent) -> R<()>,
) -> R<Listed> {
    use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
    use serde::Deserialize;
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Listed::Other(Value::Object(Map::new())));
    }
    struct State<'f> {
        each: &'f mut dyn FnMut(ListEvent) -> R<()>,
        failed: Option<Reply>,
    }
    impl State<'_> {
        fn begin(&mut self) {
            self.failed = None;
            self.hand(None);
        }
        fn hand(&mut self, event: ListEvent) {
            if self.failed.is_none() {
                if let Err(e) = (self.each)(event) {
                    self.failed = Some(e);
                }
            }
        }
    }
    /// A list's elements, each read as a tree and handed over.
    struct Elements<'s, 'f>(&'s mut State<'f>);
    impl<'de> Visitor<'de> for Elements<'_, '_> {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a list")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            self.0.begin();
            while let Some(v) = seq.next_element::<Value>()? {
                self.0.hand(Some(v));
            }
            Ok(())
        }
    }
    /// A value under the key: a list, or anything else as a tree.
    struct Under<'s, 'f>(&'s mut State<'f>);
    impl<'de> DeserializeSeed<'de> for Under<'_, '_> {
        type Value = Option<Value>;
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Option<Value>, D::Error> {
            d.deserialize_any(Either(self.0))
        }
    }
    struct Either<'s, 'f>(&'s mut State<'f>);
    impl<'de> Visitor<'de> for Either<'_, '_> {
        type Value = Option<Value>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a value")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Option<Value>, A::Error> {
            Elements(self.0).visit_seq(seq).map(|()| None)
        }
        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Option<Value>, A::Error> {
            Value::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Some)
        }
        fn visit_bool<E>(self, v: bool) -> Result<Option<Value>, E> {
            Ok(Some(Value::Bool(v)))
        }
        fn visit_i64<E>(self, v: i64) -> Result<Option<Value>, E> {
            Ok(Some(Value::from(v)))
        }
        fn visit_u64<E>(self, v: u64) -> Result<Option<Value>, E> {
            Ok(Some(Value::from(v)))
        }
        fn visit_f64<E>(self, v: f64) -> Result<Option<Value>, E> {
            Ok(Some(serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number)))
        }
        fn visit_str<E>(self, v: &str) -> Result<Option<Value>, E> {
            Ok(Some(Value::String(v.to_string())))
        }
        fn visit_string<E>(self, v: String) -> Result<Option<Value>, E> {
            Ok(Some(Value::String(v)))
        }
        fn visit_unit<E>(self) -> Result<Option<Value>, E> {
            Ok(Some(Value::Null))
        }
    }
    /// The top of the body.
    struct Top<'s, 'f, 'k>(&'s mut State<'f>, Option<&'k str>, bool);
    impl<'de> Visitor<'de> for Top<'_, '_, '_> {
        type Value = Listed;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a JSON value")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Listed, A::Error> {
            let Top(state, key, _) = self;
            let mut rest = Map::new();
            let mut listed = false;
            while let Some(k) = map.next_key::<String>()? {
                if Some(k.as_str()) == key {
                    match map.next_value_seed(Under(state))? {
                        None => {
                            listed = true;
                            rest.shift_remove(&k);
                        }
                        Some(v) => {
                            listed = false;
                            state.failed = None;
                            rest.insert(k, v);
                        }
                    }
                } else {
                    rest.insert(k, map.next_value::<Value>()?);
                }
            }
            Ok(if listed { Listed::Under } else { Listed::Other(Value::Object(rest)) })
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Listed, A::Error> {
            if self.2 {
                return Elements(self.0).visit_seq(seq).map(|()| Listed::Whole);
            }
            let mut all = Vec::new();
            while let Some(v) = seq.next_element::<Value>()? {
                all.push(v);
            }
            Ok(Listed::Other(Value::Array(all)))
        }
        fn visit_bool<E>(self, v: bool) -> Result<Listed, E> {
            Ok(Listed::Other(Value::Bool(v)))
        }
        fn visit_i64<E>(self, v: i64) -> Result<Listed, E> {
            Ok(Listed::Other(Value::from(v)))
        }
        fn visit_u64<E>(self, v: u64) -> Result<Listed, E> {
            Ok(Listed::Other(Value::from(v)))
        }
        fn visit_f64<E>(self, v: f64) -> Result<Listed, E> {
            Ok(Listed::Other(serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number)))
        }
        fn visit_str<E>(self, v: &str) -> Result<Listed, E> {
            Ok(Listed::Other(Value::String(v.to_string())))
        }
        fn visit_unit<E>(self) -> Result<Listed, E> {
            Ok(Listed::Other(Value::Null))
        }
    }
    let mut state = State { each: &mut each, failed: None };
    let invalid = |e: serde_json::Error| Reply::error(400, "248", format!("Invalid JSON: {e}"));
    let mut de = serde_json::Deserializer::from_slice(body);
    let listed = de.deserialize_any(Top(&mut state, key, whole)).map_err(invalid)?;
    de.end().map_err(invalid)?;
    match state.failed {
        Some(e) => Err(e),
        None => Ok(listed),
    }
}

pub(crate) fn str_field<'a>(v: &'a Value, name: &str) -> R<&'a str> {
    v.get(name).and_then(Value::as_str).ok_or_else(|| bad_request(format!("'{name}' is required")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every property selected (`$select=*`): `*` in the context, before
    /// any other named, as on the reference server.
    #[test]
    fn a_star_selected_is_in_the_context() {
        let opts = |select: &[&str]| QueryOptions {
            select: Some(select.iter().map(|s| s.to_string()).collect()),
            ..QueryOptions::default()
        };
        assert_eq!(select_expand_context("Element", &opts(&["*"]), 0), "(*)");
        assert_eq!(select_expand_context("Element", &opts(&["Name", "*"]), 0), "(*,Name)");
        assert_eq!(select_expand_context("Element", &opts(&["Name"]), 0), "(Name)");
    }

    /// A thread outside any request is nobody: no name, no groups and not
    /// an administrator (code that forgot to carry the caller across a
    /// thread ran as one: architecture A11).
    #[test]
    fn outside_a_request_the_caller_is_nobody() {
        let p = std::thread::spawn(|| {
            let p = principal();
            (p.user.clone(), p.groups.clone(), p.admin)
        })
        .join()
        .unwrap();
        assert_eq!(p, (String::new(), Vec::new(), false));
    }

    /// Regression: a process or chore run that failed for a name not found
    /// or taken was answered again on a node whose catalog had moved (its
    /// `404`, and the `400` every "already exists" was marked with), so it ran
    /// twice, though it may have committed or written files before failing.
    /// A refusal for a name is answered again; a run is not.
    #[test]
    fn a_failed_run_is_never_answered_again() {
        let req = |path| Request {
            method: "POST",
            path,
            query: None,
            body: b"",
            upload: None,
            conditions: Conditions::default(),
        };
        let exists = || Error::exists("Dimension", "D");
        let missing = || Error::not_found("Dimension", "D");
        assert!(not_found(&Reply::from(exists()), &req("Dimensions")));
        assert!(not_found(&Reply::from(missing()), &req("Dimensions")));
        let run = req("Processes('p')/tm1.ExecuteWithReturn");
        assert!(!not_found(&crate::process::ran(exists()), &run));
        assert!(!not_found(&crate::process::ran(missing()), &run));
        assert!(!not_found(&crate::process::ran(Error::invalid("x")), &req("ExecuteMDX")));
    }

    #[test]
    fn iso_dates() {
        assert_eq!(iso_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_ms(1_700_000_000_123), "2023-11-14T22:13:20.123Z");
        assert_eq!(iso_ms(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn selected_properties() {
        let entity = || {
            json!({ "@odata.etag": "W/\"1\"", "Name": "p", "HasSecurityAccess": false, "Code": "x" })
                .as_object()
                .cloned()
                .unwrap()
        };
        let sel = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let keys = |m: Map<String, Value>| m.keys().cloned().collect::<Vec<_>>();
        // Without one, or with `*`: everything, and no `@odata.id`.
        assert_eq!(select_props(entity(), None, Some("P('p')".into())), entity());
        assert_eq!(select_props(entity(), Some(&sel(&["*", "Code"])), Some("P('p')".into())), entity());
        // Annotations stay; names match whatever their case.
        assert_eq!(keys(select_props(entity(), Some(&sel(&["code"])), None)), ["@odata.etag", "Code"]);
        // The entity is named where its key is not among them.
        let m = select_props(entity(), Some(&sel(&["Code"])), Some("P('p')".into()));
        assert_eq!(m["@odata.id"], json!("P('p')"));
        assert_eq!(keys(m), ["@odata.id", "@odata.etag", "Code"]);
        assert!(!select_props(entity(), Some(&sel(&["name", "Code"])), Some("P('p')".into())).contains_key("@odata.id"));
        assert_eq!(keys(select_props(entity(), Some(&sel(&["Nothing"])), None)), ["@odata.etag"]);
    }

    #[test]
    fn the_context_comes_first() {
        let mut v = json!({ "Name": "p", "Code": "x" });
        prepend_context(&mut v, "$metadata#P/$entity".into());
        assert_eq!(v.as_object().unwrap().keys().collect::<Vec<_>>(), ["@odata.context", "Name", "Code"]);
        let mut list = json!([1]);
        prepend_context(&mut list, "c".into());
        assert_eq!(list, json!([1]));
    }

    /// A list read from a body as it comes: each element handed over in
    /// order; a body that is not JSON is refused as such even after an
    /// element was refused; the first refusal stops the hand-over; a key
    /// given twice counts the last time; strict as `parse_body` is.
    #[test]
    fn lists_are_read_from_bodies_as_they_come() {
        let read = |body: &str, key: Option<&str>, whole: bool, refuse: Option<i64>| {
            let mut seen: Vec<Option<Value>> = Vec::new();
            let r = read_list(body.as_bytes(), key, whole, |e| {
                let refused = refuse.is_some() && e.as_ref().and_then(|v| v.get("n")).and_then(Value::as_i64) == refuse;
                seen.push(e);
                match refused {
                    true => Err(bad_request("refused")),
                    false => Ok(()),
                }
            });
            (r, seen)
        };
        let (r, seen) = read(r#"{"a": 1, "Updates": [{"n": 1}, {"n": 2}], "b": [3]}"#, Some("Updates"), false, None);
        assert!(matches!(r, Ok(Listed::Under)));
        assert_eq!(seen, vec![None, Some(json!({"n": 1})), Some(json!({"n": 2}))]);
        // The first refusal is the answer, and nothing is handed over after it.
        let (r, seen) = read(r#"{"Updates": [{"n": 1}, {"n": 2}, {"n": 3}]}"#, Some("Updates"), false, Some(2));
        assert_eq!(r.err().map(|e| e.status), Some(400));
        assert_eq!(seen.len(), 3);
        // A body that is not JSON further on: refused as such.
        for bad in [
            r#"{"Updates": [{"n": 2}, {"n": 3},]}"#,
            r#"{"Updates": [{"n": 2}], "x": 1e999}"#,
            "{\"Updates\": [{\"n\": 2}], \"s\": \"a\nb\"}",
            r#"{"Updates": [{"n": 2}]} x"#,
        ] {
            let (r, _) = read(bad, Some("Updates"), false, Some(2));
            let e = r.err().expect(bad);
            assert!(String::from_utf8_lossy(&e.body_bytes()).contains("Invalid JSON"), "{bad}");
        }
        // A key given twice: the last counts (a list, or not one).
        let (r, seen) = read(r#"{"Updates": [{"n": 2}], "Updates": [{"n": 5}]}"#, Some("Updates"), false, Some(2));
        assert!(matches!(r, Ok(Listed::Under)));
        assert_eq!(seen.last(), Some(&Some(json!({"n": 5}))));
        let (r, _) = read(r#"{"Updates": [{"n": 2}], "Updates": 7}"#, Some("Updates"), false, Some(2));
        assert!(matches!(r, Ok(Listed::Other(v)) if v == json!({"Updates": 7})));
        // No such key, or no object: as a tree; an array is the list when allowed.
        assert!(
            matches!(read(r#"{"a": [1]}"#, Some("Updates"), false, None).0, Ok(Listed::Other(v)) if v == json!({"a": [1]}))
        );
        assert!(matches!(read(" \n", Some("Updates"), false, None).0, Ok(Listed::Other(v)) if v == json!({})));
        assert!(matches!(read("[1, 2]", Some("Updates"), false, None).0, Ok(Listed::Other(v)) if v == json!([1, 2])));
        let (r, seen) = read(r#"[{"n": 1}, 2]"#, None, true, None);
        assert!(matches!(r, Ok(Listed::Whole)));
        assert_eq!(seen, vec![None, Some(json!({"n": 1})), Some(json!(2))]);
        assert!(matches!(read(r#"{"": [1]}"#, None, true, None).0, Ok(Listed::Other(v)) if v == json!({"": [1]})));
    }

    #[test]
    fn request_bodies() {
        assert_eq!(parse_body(b"").ok(), Some(json!({})));
        assert_eq!(parse_body(b" \r\n\t").ok(), Some(json!({})));
        assert_eq!(parse_body(br#"{"a":1}"#).ok(), Some(json!({ "a": 1 })));
        assert!(parse_body(b"{").is_err());
        // Strict JSON: no raw line break inside a string.
        assert!(parse_body(b"{\"a\":\"x\ny\"}").is_err());
    }

    /// A collection and a single entity decide alike whether they are
    /// written as they are sent, on each of the conditions (they asked it
    /// in their own words, the same conditions in another order).
    #[test]
    fn written_as_sent_decides_for_collections_and_entities_alike() {
        let model = Model::default();
        let dim = |name: &str, n: usize| {
            let mut d = Dimension::new(name).unwrap();
            for i in 0..n {
                d.add_element(name, &format!("e{i}"), ElementType::Numeric).unwrap();
            }
            Arc::new(d)
        };
        let (wide, narrow) = (dim("Wide", DIRECT_ELEMENTS + 500), dim("Narrow", 10));
        let q = |s: &str| QueryOptions::parse_query(Some(s)).unwrap().0;
        let entity = |node: &Node, opts: &QueryOptions| {
            let one = written_as_sent(&model, std::slice::from_ref(node), 1, opts);
            let streamed = matches!(stream_entity(&Arc::new(model.clone()), node, opts, String::new()), Ok(Some(_)));
            assert_eq!(one, streamed, "a single entity decides as written_as_sent does");
            one
        };
        let hierarchy = |d: &Arc<Dimension>| Node::Hierarchy(d.clone(), d.name().to_string());

        // Nothing listed: nothing to write.
        assert!(!written_as_sent(&model, &[], 0, &q("")));
        // A hierarchy expanding its many elements, as an entity and as a
        // collection of one.
        let all = q("$expand=Elements");
        assert!(entity(&hierarchy(&wide), &all));
        assert!(written_as_sent(&model, &[hierarchy(&wide)], 1, &all));
        // Two levels down.
        let deep = q("$expand=Hierarchies($expand=Elements)");
        assert!(entity(&Node::Dimension(wide.clone()), &deep));
        assert!(written_as_sent(&model, &[Node::Dimension(wide.clone())], 1, &deep));
        // Few elements: made whole.
        assert!(!entity(&hierarchy(&narrow), &all));
        assert!(!written_as_sent(&model, &[hierarchy(&narrow)], 1, &all));
        // The same many elements filtered on the way: an expansion that
        // could fail half way is made whole, large or not.
        let filtered = q("$expand=Elements($filter=Name eq 'e1')");
        assert!(!entity(&hierarchy(&wide), &filtered));
        assert!(!written_as_sent(&model, &[hierarchy(&wide)], 1, &filtered));

        // Many elements listed by themselves.
        let elements = match hierarchy(&wide).nav(&model, "Elements") {
            Some(Nav::Many(list)) => list,
            _ => panic!("elements"),
        };
        let n = elements.len();
        assert!(written_as_sent(&model, &elements, n, &q("")));
        assert!(written_as_sent(&model, &elements, n, &q("$expand=Parents")));
        // Not after a `$top` leaves few of them.
        assert!(!written_as_sent(&model, &elements, 10, &q("")));
        // Not where an expansion is filtered, however many there are.
        assert!(!written_as_sent(&model, &elements, n, &q("$expand=Parents($filter=Name eq 'x')")));
        // Nor where an expansion names nothing there is.
        assert!(!written_as_sent(&model, &elements, n, &q("$expand=Nothing")));
    }

    #[test]
    fn keys_are_escaped() {
        assert_eq!(key("}ElementAttributes_P"), "('%7DElementAttributes_P')");
        assert_eq!(key("it's"), "('it''s')");
    }
}
