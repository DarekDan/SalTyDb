//! Authentication: The reference server native users (HTTP Basic), OAuth 2.0 / OpenID Connect
//! bearer tokens, application tokens, session cookies, and administrators
//! acting as another user. See `docs/security.md`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::Argon2;
use axum::http::HeaderMap;
use base64::Engine;
use parking_lot::{Mutex, RwLock};
use saltydb_core::security::{Principal, ADMIN, SECURITY_ADMIN};
use saltydb_core::{Database, Op};

use crate::config::SecurityMode;
use serde_json::Value;

use crate::rest::{Body, Reply};

/// Who a request runs as (sendable; turned into a `Principal` per request).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub user: String,
    pub groups: Vec<String>,
    pub admin: bool,
}

impl Identity {
    pub fn system() -> Identity {
        Identity { user: "Admin".into(), groups: vec![ADMIN.into()], admin: true }
    }

    pub fn principal(&self) -> Principal {
        Principal::new(self.user.clone(), self.groups.clone(), self.admin)
    }

    fn from_principal(p: &Principal) -> Identity {
        Identity { user: p.user.clone(), groups: p.groups.clone(), admin: p.admin }
    }
}

/// Name of the session cookie.
pub const SESSION_COOKIE: &str = "SalTyDBSessionToken";

/// Claims of a session token.
#[derive(serde::Serialize, serde::Deserialize)]
struct SessionClaims {
    /// The user.
    sub: String,
    /// The session's public number.
    sid: u64,
    /// Issued at (seconds since the Unix epoch).
    iat: u64,
}

/// Sessions of one database. The session cookie is a JWT (HS256, signed
/// with a key generated when the server starts) naming the user and the
/// session number; the server keeps each session's last use, so sessions
/// expire when idle and can be closed.
pub struct Sessions {
    open: Mutex<Open>,
    timeout: Duration,
    /// How long a session lasts however busy (`Security.SessionMaxHours`).
    lifetime: Option<Duration>,
    next: std::sync::atomic::AtomicU64,
    encoding: jsonwebtoken::EncodingKey,
    decoding: jsonwebtoken::DecodingKey,
}

/// The open sessions.
struct Open {
    /// Session number -> (identity, last use).
    map: HashMap<u64, (Identity, Instant)>,
    /// The session a credential that is sent with every request signs in
    /// to (an application token, an OAuth token): its key -> the session's
    /// number and cookie. Without it each such request opened a session of
    /// its own, kept until the idle timeout: a thousand requests a second
    /// were millions of sessions an hour.
    by_credential: HashMap<String, (u64, String)>,
    /// Session numbers currently tracked in `by_credential`, for `O(1)` lookup.
    credential_sids: std::collections::HashSet<u64>,
    /// What a session's identity was last read from (see `Stamp`): read
    /// again when the users or their groups have changed since.
    read_at: HashMap<u64, Stamp>,
    /// The user's password as a session knew it (a fingerprint of its
    /// hash): a session whose user's password has changed since is closed
    /// (security L5), the one that changed it excepted.
    password_at: HashMap<u64, u64>,
    /// Sessions opened for a request whose cookie has not come back yet:
    /// a client that sends its password with every request and keeps no
    /// cookie opens one with each, and they were kept for the whole idle
    /// timeout (a thousand requests a second, 3.6 million sessions an
    /// hour: memory audit 22). Gone after `UNCONFIRMED_IDLE`.
    unconfirmed: std::collections::HashSet<u64>,
    /// When each session was opened (for `Sessions::lifetime`).
    opened: HashMap<u64, Instant>,
    /// When each session's user last gave their credentials: when it was
    /// opened, and at each request that sent them again
    /// (`Security.ReauthMinutes`).
    proved: HashMap<u64, Instant>,
    /// When idle sessions were last swept out.
    swept: Instant,
}

/// What a user's groups are read from, as it was when they were read: the
/// version of the memberships, and the dimensions of users and of groups
/// (by their addresses, held so that they stay their own).
#[derive(Clone)]
struct Stamp {
    memberships: u64,
    clients: Arc<saltydb_core::Dimension>,
    groups: Option<Arc<saltydb_core::Dimension>>,
}

impl Stamp {
    fn of(model: &saltydb_core::Model, clients: &Arc<saltydb_core::Dimension>) -> Stamp {
        Stamp {
            memberships: model.cube(saltydb_core::security::CLIENT_GROUPS).map_or(0, |c| c.data_version()),
            clients: clients.clone(),
            groups: model.dimension(saltydb_core::security::GROUPS).ok().cloned(),
        }
    }

    fn same(&self, other: &Stamp) -> bool {
        self.memberships == other.memberships
            && Arc::ptr_eq(&self.clients, &other.clients)
            && match (&self.groups, &other.groups) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}

/// Idle sessions are swept out at most this often (a session past its time
/// is refused when it is looked up, swept or not).
const SWEEP_EVERY: Duration = Duration::from_secs(1);

/// How long a session whose cookie never came back is kept.
const UNCONFIRMED_IDLE: Duration = Duration::from_secs(60);

impl Open {
    /// Sweeps idle sessions out when that is due. (Every request did, a
    /// pass over all sessions under the lock.)
    fn sweep(&mut self, timeout: Duration, lifetime: Option<Duration>, now: Instant, force: bool) {
        if !force && now.duration_since(self.swept) < SWEEP_EVERY {
            return;
        }
        self.swept = now;
        let (unconfirmed, opened) = (&mut self.unconfirmed, &self.opened);
        self.map.retain(|sid, (_, t)| {
            let idle = now.duration_since(*t);
            idle < timeout
                && (idle < UNCONFIRMED_IDLE || !unconfirmed.contains(sid))
                && !past(opened, *sid, lifetime, now)
        });
        let map = &self.map;
        self.opened.retain(|sid, _| map.contains_key(sid));
        self.proved.retain(|sid, _| map.contains_key(sid));
        unconfirmed.retain(|sid| map.contains_key(sid));
        self.by_credential.retain(|_, (sid, _)| map.contains_key(sid));
        self.credential_sids.retain(|sid| map.contains_key(sid));
        self.read_at.retain(|sid, _| map.contains_key(sid));
        self.password_at.retain(|sid, _| map.contains_key(sid));
    }
}

/// Whether a session has outlived `lifetime`.
fn past(opened: &HashMap<u64, Instant>, sid: u64, lifetime: Option<Duration>, now: Instant) -> bool {
    match (lifetime, opened.get(&sid)) {
        (Some(most), Some(at)) => now.duration_since(*at) >= most,
        _ => false,
    }
}

/// A session as listed in `Sessions` (the token itself stays secret).
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub number: u64,
    pub user: String,
}

impl Sessions {
    pub fn new(timeout_minutes: u64) -> Sessions {
        crate::jwt::install();
        let mut key = zeroize::Zeroizing::new([0u8; 32]);
        random_bytes(&mut *key);
        Sessions {
            open: Mutex::new(Open {
                map: HashMap::new(),
                by_credential: HashMap::new(),
                credential_sids: std::collections::HashSet::new(),
                read_at: HashMap::new(),
                password_at: HashMap::new(),
                unconfirmed: std::collections::HashSet::new(),
                opened: HashMap::new(),
                proved: HashMap::new(),
                swept: Instant::now(),
            }),
            timeout: Duration::from_secs(timeout_minutes.max(1) * 60),
            lifetime: None,
            next: std::sync::atomic::AtomicU64::new(1),
            encoding: jsonwebtoken::EncodingKey::from_secret(&*key).expect("a key of 32 bytes"),
            decoding: jsonwebtoken::DecodingKey::from_secret(&*key).expect("a key of 32 bytes"),
        }
    }

    /// Sessions that last at most `hours` however busy (0: no limit).
    pub fn with_lifetime(mut self, hours: u64) -> Sessions {
        self.lifetime = (hours > 0).then(|| Duration::from_secs(hours.saturating_mul(3600)));
        self
    }

    /// The session number of a valid token (signature and claims checked;
    /// whether the session is still open is up to the caller).
    fn decode(&self, token: &str) -> Option<(u64, String)> {
        let mut v = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256);
        // Expiry is the server's idle timeout, not a claim.
        v.validate_exp = false;
        v.required_spec_claims.clear();
        let data = jsonwebtoken::decode::<SessionClaims>(token, &self.decoding, &v).ok()?;
        Some((data.claims.sid, data.claims.sub))
    }

    fn get(&self, token: &str) -> Option<Identity> {
        let (sid, user) = self.decode(token)?;
        let mut open = self.open.lock();
        let now = Instant::now();
        open.sweep(self.timeout, self.lifetime, now, false);
        if past(&open.opened, sid, self.lifetime, now) {
            open.map.remove(&sid);
            return None;
        }
        let (identity, last) = open.map.get_mut(&sid)?;
        if now.duration_since(*last) >= self.timeout {
            open.map.remove(&sid);
            return None;
        }
        if !identity.user.eq_ignore_ascii_case(&user) {
            return None;
        }
        *last = now;
        let identity = identity.clone();
        // (Its cookie came back: kept for the idle timeout from now on.)
        open.unconfirmed.remove(&sid);
        Some(identity)
    }

    /// The identity of a session as its user is now: none once the user
    /// is gone or disabled (the session is closed), and with the groups
    /// the user has now, not those of the day the session was opened. A
    /// session kept busy outlived everything it was given otherwise: a
    /// dismissed administrator stayed one. (Read again only when the users
    /// or the memberships have changed. A session a credential opens with
    /// every request keeps that credential's groups, which are read with
    /// each of its requests.)
    fn current(&self, token: &str, db: &Database) -> Option<Identity> {
        let (sid, user) = self.decode(token)?;
        let model = db.model();
        let clients = model.dimension(saltydb_core::security::CLIENTS).ok();
        if let Some(clients) = clients {
            let known = clients.default_hierarchy().is_some_and(|h| clients.lookup_in(h, &user).is_ok());
            if !known || model.user(&user).is_some_and(|u| !u.enabled) {
                self.open.lock().map.remove(&sid);
                return None;
            }
        }
        let password = clients.is_some().then(|| password_print(&model, &user));
        let stamp = clients.map(|c| Stamp::of(&model, c));
        let identity = {
            let mut open = self.open.lock();
            let now = Instant::now();
            open.sweep(self.timeout, self.lifetime, now, false);
            if past(&open.opened, sid, self.lifetime, now) {
                open.map.remove(&sid);
                return None;
            }
            let (held, last) = open.map.get_mut(&sid)?;
            if now.duration_since(*last) >= self.timeout {
                open.map.remove(&sid);
                return None;
            }
            if !held.user.eq_ignore_ascii_case(&user) {
                return None;
            }
            *last = now;
            let current = held.clone();
            open.unconfirmed.remove(&sid);
            if let Some(password) = password {
                match open.password_at.get(&sid) {
                    Some(known) if *known != password => {
                        open.map.remove(&sid);
                        return None;
                    }
                    Some(_) => {}
                    None => {
                        open.password_at.insert(sid, password);
                    }
                }
            }
            match stamp {
                None => return Some(current),
                Some(ref s)
                    if open.credential_sids.contains(&sid)
                        || open.read_at.get(&sid).is_some_and(|read| read.same(s)) =>
                {
                    return Some(current);
                }
                Some(s) => (current.user, s),
            }
        };
        let fresh = Principal::for_user(&model, &identity.0).map(|p| Identity::from_principal(&p))?;
        let mut open = self.open.lock();
        if let Some((held, _)) = open.map.get_mut(&sid) {
            *held = fresh.clone();
        }
        open.read_at.insert(sid, identity.1);
        Some(fresh)
    }

    fn sign(&self, user: &str, sid: u64) -> String {
        let iat = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let claims = SessionClaims { sub: user.to_string(), sid, iat };
        jsonwebtoken::encode(&jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256), &claims, &self.encoding)
            .expect("HS256 signing cannot fail")
    }

    fn create(&self, identity: Identity) -> String {
        let sid = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let token = self.sign(&identity.user, sid);
        let mut open = self.open.lock();
        let now = Instant::now();
        open.map.insert(sid, (identity, now));
        open.opened.insert(sid, now);
        open.proved.insert(sid, now);
        open.unconfirmed.insert(sid);
        token
    }

    /// The session of a credential sent with every request (see
    /// `Open::by_credential`): its cookie, and whether it was opened just
    /// now. The session is the identity's as it is at this request (the
    /// user's groups may have changed since the last one).
    fn for_credential(&self, key: &str, identity: &Identity) -> (String, bool) {
        let mut open = self.open.lock();
        let now = Instant::now();
        open.sweep(self.timeout, self.lifetime, now, false);
        if let Some((sid, token)) = open.by_credential.get(key).cloned() {
            // (Past its lifetime: a new session, the credential being proved
            // again with each request.)
            let expired = past(&open.opened, sid, self.lifetime, now);
            if let Some((held, last)) =
                open.map.get_mut(&sid).filter(|(_, last)| !expired && now.duration_since(*last) < self.timeout)
            {
                if held.user.eq_ignore_ascii_case(&identity.user) {
                    if held != identity {
                        *held = identity.clone();
                    }
                    *last = now;
                    open.proved.insert(sid, now);
                    return (token, false);
                }
            }
        }
        let sid = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let token = self.sign(&identity.user, sid);
        open.map.insert(sid, (identity.clone(), now));
        open.opened.insert(sid, now);
        open.proved.insert(sid, now);
        if let Some((old_sid, _)) = open.by_credential.insert(key.to_string(), (sid, token.clone())) {
            open.credential_sids.remove(&old_sid);
        }
        open.credential_sids.insert(sid);
        (token, true)
    }

    /// Live sessions, by number.
    pub fn list(&self) -> Vec<SessionInfo> {
        let mut open = self.open.lock();
        open.sweep(self.timeout, self.lifetime, Instant::now(), true);
        let mut out: Vec<SessionInfo> =
            open.map.iter().map(|(n, (i, _))| SessionInfo { number: *n, user: i.user.clone() }).collect();
        out.sort_by_key(|s| s.number);
        out
    }

    /// The public number of an open session's token.
    pub fn number(&self, token: &str) -> Option<u64> {
        let (sid, _) = self.decode(token)?;
        self.open.lock().map.contains_key(&sid).then_some(sid)
    }

    /// Ends a session by its public number.
    pub fn close_number(&self, number: u64) -> bool {
        self.open.lock().map.remove(&number).is_some()
    }

    /// Ends a session (the close action on `ActiveSession`).
    pub fn close(&self, token: &str) {
        if let Some((sid, _)) = self.decode(token) {
            self.open.lock().map.remove(&sid);
        }
    }

    /// Takes the user's password as it is now as the one a session knows:
    /// when it is opened, and after the session itself changed it.
    pub fn pin_password(&self, token: &str, model: &saltydb_core::Model) {
        if let Some((sid, user)) = self.decode(token) {
            let password = password_print(model, &user);
            let mut open = self.open.lock();
            if open.map.contains_key(&sid) {
                open.password_at.insert(sid, password);
            }
        }
    }

    /// Notes that a session's user gave their credentials with this request.
    fn proved(&self, token: &str) {
        if let Some((sid, _)) = self.decode(token) {
            let mut open = self.open.lock();
            if open.map.contains_key(&sid) {
                open.proved.insert(sid, Instant::now());
            }
        }
    }

    /// Whether a session's user gave their credentials less than `within`
    /// ago (`Security.ReauthMinutes`).
    pub fn proved_within(&self, token: &str, within: Duration) -> bool {
        let Some((sid, _)) = self.decode(token) else { return false };
        self.open.lock().proved.get(&sid).is_some_and(|at| at.elapsed() < within)
    }

    /// Moves back when every session's user last gave their credentials.
    #[cfg(any(test, feature = "test-support"))]
    pub fn age_proofs(&self, by: Duration) {
        for at in self.open.lock().proved.values_mut() {
            *at = at.checked_sub(by).unwrap_or(*at);
        }
    }

    /// Whether a user has an active session (`IsActive`).
    pub fn is_active(&self, user: &str) -> bool {
        self.open.lock().map.values().any(|(i, _)| i.user.eq_ignore_ascii_case(user))
    }
}

/// A fingerprint of a user's password hash (0 without one).
fn password_print(model: &saltydb_core::Model, user: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let Some(hash) = model.user(user).and_then(|u| u.password_hash.as_deref()) else { return 0 };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    hash.hash(&mut h);
    h.finish() | 1
}

/// What every application token starts with: told apart from an OAuth
/// token by it, and easy to find where it should not be (a log, a file).
pub const API_TOKEN_PREFIX: &str = "sdb_";

/// A new application token: the secret (shown once) and the record kept
/// (its hash). 256 random bits, so a fast hash is enough to keep it.
pub fn new_api_token(name: &str, expires_in_days: Option<f64>) -> (String, saltydb_core::security::ApiToken) {
    let mut secret = [0u8; 32];
    random_bytes(&mut secret);
    let mut id = [0u8; 8];
    random_bytes(&mut id);
    let token = format!("{API_TOKEN_PREFIX}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(secret));
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let record = saltydb_core::security::ApiToken {
        id: id.iter().map(|b| format!("{b:02x}")).collect(),
        name: name.to_string(),
        hash: token_hash(&token),
        created_ms: now,
        // (Saturating: a huge number of days wrapped to a time already past.)
        expires_ms: expires_in_days.map(|d| now.saturating_add((d * 86_400_000.0) as u64)),
    };
    (token, record)
}

fn token_hash(token: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, token.as_bytes()).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The user an application token signs in as (a token that is known, not
/// expired, and whose user is enabled).
fn api_token(db: &Arc<Database>, token: &str) -> Option<Identity> {
    let model = db.model();
    let (user, t) = model.token(&token_hash(token))?;
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    if !user.enabled || t.expires_ms.is_some_and(|e| e <= now) {
        return None;
    }
    if !may_sign_in(db, user, None) {
        return None;
    }
    Principal::for_user(&model, &user.name).map(|p| Identity::from_principal(&p))
}

const DAY_MS: u64 = 86_400_000;

/// The time the account rules (`Security.MaxInactiveDays`,
/// `Security.PasswordMaxAgeDays`) are judged at.
fn now_ms() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    #[cfg(feature = "test-support")]
    let now = now + DAYS_AHEAD.load(std::sync::atomic::Ordering::Relaxed) * DAY_MS;
    now
}

/// Days the account rules are judged ahead of the clock (a test of them
/// that does not wait).
#[cfg(feature = "test-support")]
static DAYS_AHEAD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Judges the account rules `days` ahead of the clock from now on.
#[cfg(feature = "test-support")]
pub fn judge_accounts_days_ahead(days: u64) {
    DAYS_AHEAD.store(days, std::sync::atomic::Ordering::Relaxed);
}

/// Whether `user` is an administrator and no other enabled user is one:
/// never disabled or locked out by a rule of the configuration (nobody
/// could enable it again).
fn only_administrator(model: &saltydb_core::Model, user: &str) -> bool {
    let administers = |name: &str| Principal::for_user(model, name).is_some_and(|p| p.admin);
    administers(user) && !model.users().any(|u| u.enabled && !u.name.eq_ignore_ascii_case(user) && administers(&u.name))
}

/// Whether an account whose credentials were right may sign in, by
/// `Security.MaxInactiveDays` and, signing in with a password (`from`:
/// where from), `Security.PasswordMaxAgeDays`. An account unused for
/// longer than the days is disabled. A sign-in let through is noted as the
/// account's last use, at most once a day (a write of the model each time).
fn may_sign_in(db: &Arc<Database>, user: &saltydb_core::security::UserInfo, from: Option<&str>) -> bool {
    let cfg = crate::config::security(db);
    let now = now_ms();
    let days = |n: u32| u64::from(n) * DAY_MS;
    let model = db.model();
    if cfg.max_inactive_days > 0 && now.saturating_sub(user.last_active_ms) > days(cfg.max_inactive_days) {
        if only_administrator(&model, &user.name) {
            tracing::warn!(
                database = db.name(),
                user = user.name,
                "the only administrator is unused for longer than Security.MaxInactiveDays: not disabled"
            );
        } else {
            let n = cfg.max_inactive_days;
            match db.execute(vec![Op::UpdateUser {
                name: user.name.clone(),
                friendly_name: None,
                password_hash: None,
                enabled: Some(false),
                earlier_kept: 0,
            }]) {
                Ok(_) => {
                    tracing::warn!(
                        database = db.name(),
                        user = user.name,
                        days = n,
                        "account disabled: not used for longer than Security.MaxInactiveDays"
                    );
                    db.audit_event(&user.name, "User", &user.name, format!("Disabled after {n} days unused"));
                }
                Err(e) => {
                    tracing::error!(
                        database = db.name(),
                        user = user.name,
                        days = n,
                        error = %e,
                        "could not disable account after Security.MaxInactiveDays"
                    );
                }
            }
            return false;
        }
    }
    if let Some(from) = from {
        let expired = user.password_set_ms.is_some_and(|at| now.saturating_sub(at) > days(cfg.password_max_age_days));
        if cfg.password_max_age_days > 0 && expired {
            if only_administrator(&model, &user.name) {
                tracing::warn!(
                    database = db.name(),
                    user = user.name,
                    "the only administrator's password is older than Security.PasswordMaxAgeDays: let in"
                );
            } else {
                if first_sign_in_lately(db, &user.name, from, "an expired password") {
                    let n = cfg.password_max_age_days;
                    db.audit_event(
                        &user.name,
                        "User",
                        &user.name,
                        format!("Sign-in refused from {from}: the password is older than {n} days"),
                    );
                }
                return false;
            }
        }
    }
    note_sign_in(db, user);
    true
}

/// Notes a sign-in as the account's last use, when the last noted is a
/// day old or more.
fn note_sign_in(db: &Database, user: &saltydb_core::security::UserInfo) {
    if now_ms().saturating_sub(user.last_active_ms) >= DAY_MS {
        let _ = db.execute(vec![Op::UserSignedIn { name: user.name.clone() }]);
    }
}

/// The user an administrator acts as (the impersonation header: see
/// `compat::IMPERSONATE_HEADER`), or why not, as the reference server
/// decides: administrators and data administrators may, never as an
/// administrator, and a data administrator not as a security administrator
/// (rights it does not have).
fn impersonate(db: &Arc<Database>, caller: &Identity, headers: &HeaderMap) -> Result<Option<Identity>, Reply> {
    let Some(target) = headers.get(crate::compat::IMPERSONATE_HEADER).and_then(|v| v.to_str().ok()).map(str::trim)
    else {
        return Ok(None);
    };
    if target.is_empty() {
        return Ok(None);
    }
    let text = |status: u16, text: &str| Reply::new(status, Body::Text(text.to_string()));
    let caller = caller.principal();
    if !caller.can_change_model() {
        return Err(text(
            403,
            "Error: Forbidden\nYou need to be a (data-)administrator to be able to impersonate another user.\n",
        ));
    }
    let model = db.model();
    let Some(user) = model.user(target) else {
        return Err(text(400, "Error: Bad Request\nThe user specified in the impersonation request does not exist.\n"));
    };
    let Some(p) = Principal::for_user(&model, &user.name) else {
        return Err(text(400, "Error: Bad Request\nThe user specified in the impersonation request does not exist.\n"));
    };
    if p.admin || !user.enabled || (p.in_group(SECURITY_ADMIN) && !caller.admin) {
        return Err(text(403, "Error: Forbidden\nYou have insufficient rights to impersonate the user specified!\n"));
    }
    tracing::info!(database = db.name(), administrator = caller.user, user = user.name, "acting as another user");
    Ok(Some(Identity::from_principal(&p)))
}

/// Whether a password is the configured administrator's first one
/// (`AdminPassword`, or the password `AdminPasswordHash` was made from).
fn is_first_password(cfg: &crate::config::SecurityConfig, password: &str) -> bool {
    (!cfg.admin_password.is_empty() && same_text(password, &cfg.admin_password))
        || (!cfg.admin_password_hash.is_empty() && verify_password(&cfg.admin_password_hash, password))
}

/// Whether a text is a password hash this server reads (an Argon2 one).
pub fn is_password_hash(text: &str) -> bool {
    PasswordHash::new(text).is_ok_and(|h| h.algorithm.as_str().starts_with("argon2"))
}

/// Random bytes from the system (keys, secrets, ids).
fn random_bytes(out: &mut [u8]) {
    use ring::rand::SecureRandom;
    ring::rand::SystemRandom::new().fill(out).expect("the system's random numbers");
}

/// An Argon2id hash of a password, with a random salt of its own.
pub fn hash_password(password: &str) -> String {
    Argon2::default().hash_password(password.as_bytes()).map(|h| h.to_string()).unwrap_or_default()
}

/// Whether `password` is the user's current one.
pub(crate) fn is_password_of(model: &saltydb_core::Model, user: &str, password: &str) -> bool {
    model.user(user).and_then(|u| u.password_hash.as_deref()).is_some_and(|h| verify_password(h, password))
}

pub fn verify_password(hash: &str, password: &str) -> bool {
    let _turn = Verifying::enter();
    PasswordHash::new(hash).is_ok_and(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
}

/// A turn at checking a password: each check takes a core and some 19 MiB
/// for a while, on purpose, and logins sent by the hundred would take the
/// machine with them. As many at once as there are cores; the rest wait.
struct Verifying;

static VERIFYING: (parking_lot::Mutex<usize>, parking_lot::Condvar) =
    (parking_lot::Mutex::new(0), parking_lot::Condvar::new());

impl Verifying {
    fn enter() -> Verifying {
        let most = saltydb_core::numa::cores().max(2);
        let mut running = VERIFYING.0.lock();
        while *running >= most {
            VERIFYING.1.wait(&mut running);
        }
        *running += 1;
        Verifying
    }
}

impl Drop for Verifying {
    fn drop(&mut self) {
        *VERIFYING.0.lock() -= 1;
        VERIFYING.1.notify_one();
    }
}

/// Wrong passwords in a row for one name from one address (security M10).
struct Guesses {
    wrong: u32,
    last: std::time::Instant,
}

type Guesser = (String, String, Option<std::net::IpAddr>);

static GUESSES: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashMap<Guesser, Guesses>>> =
    std::sync::LazyLock::new(Default::default);

/// Wrong passwords that cost nothing; each one after them doubles the time
/// its sender is held off for that name.
const FREE_GUESSES: u32 = 5;
const LONGEST_HOLD: std::time::Duration = std::time::Duration::from_secs(300);
/// A name's wrong guesses are forgotten after this long without another.
const GUESSES_KEPT: std::time::Duration = std::time::Duration::from_secs(900);
const MOST_GUESSERS: usize = 100_000;

fn hold_after(wrong: u32) -> std::time::Duration {
    match wrong.checked_sub(FREE_GUESSES) {
        None => std::time::Duration::ZERO,
        Some(over) => std::time::Duration::from_secs(1 << over.min(16)).min(LONGEST_HOLD),
    }
}

fn guesser(db: &Database, user: &str, peer: Option<std::net::IpAddr>) -> Guesser {
    // (The name as it was sent, a user's or not: what is kept does not tell
    // which, and a long one is not kept whole.)
    let name: String = user.chars().take(128).flat_map(char::to_lowercase).collect();
    // (The database by where it is kept: two of one name are two.)
    (db.config().storage.data_directory.display().to_string(), name, peer)
}

/// Whether logins for this name from this address are held off: answered
/// as a wrong password, without looking at the password.
fn held_off(who: &Guesser) -> bool {
    GUESSES.lock().get(who).is_some_and(|g| g.last.elapsed() < hold_after(g.wrong))
}

/// Room for one more guesser among `most`: those forgotten by now go, and
/// if that is not enough, the tenth that guessed longest ago. (All of them
/// went before: a flood of names from one sender let go of every hold, the
/// one on the account it was guessing at among them.)
fn make_room(all: &mut std::collections::HashMap<Guesser, Guesses>, most: usize) {
    if all.len() < most {
        return;
    }
    all.retain(|_, g| g.last.elapsed() < GUESSES_KEPT);
    if all.len() < most {
        return;
    }
    let mut times: Vec<std::time::Instant> = all.values().map(|g| g.last).collect();
    let go = (times.len() / 10).max(1);
    let (_, newest_going, _) = times.select_nth_unstable(go - 1);
    let newest_going = *newest_going;
    // (Held-off guessers stay while any other can go: a hold is what the
    // table is for.)
    let mut left = go;
    all.retain(|_, g| {
        let goes = left > 0 && g.last <= newest_going && g.last.elapsed() >= hold_after(g.wrong);
        left -= usize::from(goes);
        !goes
    });
    if all.len() >= most {
        let mut left = go;
        all.retain(|_, g| {
            let goes = left > 0 && g.last <= newest_going;
            left -= usize::from(goes);
            !goes
        });
    }
}

fn guessed_wrong(who: Guesser) {
    let mut all = GUESSES.lock();
    make_room(&mut all, MOST_GUESSERS);
    let g = all.entry(who).or_insert(Guesses { wrong: 0, last: std::time::Instant::now() });
    if g.last.elapsed() >= GUESSES_KEPT {
        g.wrong = 0;
    }
    g.wrong += 1;
    g.last = std::time::Instant::now();
}

/// The work of checking a password, for a name that is no user: a login
/// that is answered at once tells its sender that the name is nobody's,
/// and one that takes a hash's time that it is somebody's.
fn spend_a_check(password: &str) {
    static NOBODY: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| hash_password("nobody's password"));
    let _ = verify_password(&NOBODY, password);
}

/// Whether two secrets are the same, in a time that does not tell where they
/// first differ (`subtle`, which keeps the compiler from cutting the
/// comparison short).
pub(crate) fn same_text(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

/// JSON Web Key Set cache for bearer tokens.
#[derive(Default)]
pub struct Jwks {
    keys: RwLock<Option<jsonwebtoken::jwk::JwkSet>>,
    /// When the keys were last fetched because a token named a key that is
    /// not among them.
    refetched: Mutex<Option<Instant>>,
    /// When a fetch last failed, and why.
    failed: Mutex<Option<(Instant, String)>>,
}

/// A token naming an unknown key has the keys fetched again (keys rotate),
/// but not more often than this: anyone can send such a token, and each
/// fetch is a request to the identity provider.
const JWKS_REFETCH_EVERY: Duration = Duration::from_secs(30);

impl Jwks {
    fn load(&self, cfg: &crate::config::OAuthConfig, force: bool) -> Result<jsonwebtoken::jwk::JwkSet, String> {
        if let Some(k) = self.keys.read().as_ref() {
            if !force {
                return Ok(k.clone());
            }
            let mut last = self.refetched.lock();
            if last.is_some_and(|t| t.elapsed() < JWKS_REFETCH_EVERY) {
                return Ok(k.clone());
            }
            *last = Some(Instant::now());
        }
        // A provider that does not answer is not asked again with every
        // token sent meanwhile (each such request waited for it, on a
        // thread of its own; security L7). (A file is read every time.)
        if let Some((at, why)) = self.failed.lock().as_ref() {
            if cfg.jwks_file.is_none() && at.elapsed() < JWKS_REFETCH_EVERY {
                return Err(why.clone());
            }
        }
        let fetched = self.fetch(cfg);
        *self.failed.lock() = fetched.as_ref().err().map(|why| (Instant::now(), why.clone()));
        let set = fetched?;
        *self.keys.write() = Some(set.clone());
        Ok(set)
    }

    fn fetch(&self, cfg: &crate::config::OAuthConfig) -> Result<jsonwebtoken::jwk::JwkSet, String> {
        let text = if let Some(f) = &cfg.jwks_file {
            std::fs::read_to_string(f).map_err(|e| format!("cannot read {}: {e}", f.display()))?
        } else if let Some(url) = &cfg.jwks_url {
            let agent = crate::outbound_tls::agent(Duration::from_secs(10));
            agent.get(url).call().map_err(|e| e.to_string())?.body_mut().read_to_string().map_err(|e| e.to_string())?
        } else {
            return Err("OAuth needs JwksUrl or JwksFile".into());
        };
        serde_json::from_str(&text).map_err(|e| format!("invalid JWKS: {e}"))
    }
}

pub enum Outcome {
    Allowed { identity: Identity, new_session: Option<String> },
    Denied(Reply),
}

fn unauthorized(mode: SecurityMode) -> Reply {
    let mut r = Reply::new(401, Body::Empty);
    let challenge = match mode {
        SecurityMode::OAuth => "Bearer",
        SecurityMode::Mixed => "Basic realm=\"SalTyDB\", Bearer",
        _ => "Basic realm=\"SalTyDB\"",
    };
    r.headers.push(("WWW-Authenticate", challenge.to_string()));
    r
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all("cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|p| p.trim().split_once('='))
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.to_string())
}

/// The session id a request carries, if any.
pub fn session_id(headers: &HeaderMap) -> Option<String> {
    cookie(headers, SESSION_COOKIE)
}

/// Authenticates a request against a database.
pub fn authenticate(
    db: &Arc<Database>,
    sessions: &Sessions,
    jwks: &Jwks,
    headers: &HeaderMap,
    peer: Option<std::net::IpAddr>,
) -> Outcome {
    let cfg = crate::config::security(db);
    if cfg.mode == SecurityMode::None {
        return Outcome::Allowed { identity: Identity::system(), new_session: None };
    }
    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(str::trim).unwrap_or("");
    if auth.is_empty() {
        if let Some(identity) = session_id(headers).and_then(|id| sessions.current(&id, db)) {
            return Outcome::Allowed { identity, new_session: None };
        }
        return Outcome::Denied(unauthorized(cfg.mode));
    }
    let (scheme, value) = auth.split_once(' ').unwrap_or((auth, ""));
    let value = value.trim();
    // How and from where, for the audit log (security R3).
    let from = peer.map_or_else(|| "an unknown address".to_string(), |p| p.to_string());
    let how = match scheme.to_ascii_lowercase().as_str() {
        "bearer" if value.starts_with(API_TOKEN_PREFIX) => "an application token",
        "basic" => "a password",
        "bearer" => "an identity provider's token",
        _ => "an unknown scheme",
    };
    // (A token is sent with every request: its requests share a session.)
    let mut stateless = false;
    let identity = match scheme.to_ascii_lowercase().as_str() {
        // Application tokens sign in whatever the mode (there is security).
        "bearer" if value.starts_with(API_TOKEN_PREFIX) => {
            stateless = true;
            api_token(db, value)
        }
        "basic" if matches!(cfg.mode, SecurityMode::Basic | SecurityMode::Mixed) => basic(db, value, peer),
        "bearer" if matches!(cfg.mode, SecurityMode::OAuth | SecurityMode::Mixed) => {
            stateless = true;
            bearer(db, jwks, value)
        }
        _ => None,
    };
    // An administrator acting as another user: the request, and the session
    // it opens, are that user's. (Read with credentials only: a session's
    // requests keep the session's user.)
    let identity = match identity {
        Some(caller) => match impersonate(db, &caller, headers) {
            Ok(Some(user)) => Some(user),
            Ok(None) => Some(caller),
            Err(reply) => {
                if reply.status == 403 {
                    let target = headers.get(crate::compat::IMPERSONATE_HEADER).and_then(|v| v.to_str().ok());
                    audit_refusal(db, &caller.user, "act as", target.unwrap_or_default().trim());
                }
                return Outcome::Denied(reply);
            }
        },
        None => None,
    };
    match identity {
        Some(identity) => {
            // Reuse the client's session when it is still valid.
            let (new_session, opened) = match session_id(headers).and_then(|id| sessions.get(&id).map(|i| (id, i))) {
                Some((id, existing)) if existing == identity => {
                    sessions.proved(&id);
                    (None, false)
                }
                _ if stateless => {
                    // Keyed by the credential and who it acts as (an
                    // administrator's token acts as several users).
                    let key = format!("{}\n{}", token_hash(value), identity.user.to_lowercase());
                    let (token, opened) = sessions.for_credential(&key, &identity);
                    (Some(token), opened)
                }
                _ => {
                    let token = sessions.create(identity.clone());
                    sessions.pin_password(&token, &db.model());
                    (Some(token), true)
                }
            };
            // A sign-in is a new session (a session's later requests, and a
            // token's, are not sign-ins of their own).
            if opened && first_sign_in_lately(db, &identity.user, &from, how) {
                db.audit_event(&identity.user, "User", &identity.user, format!("Signed in with {how} from {from}"));
            }
            Outcome::Allowed { identity, new_session }
        }
        None => {
            // (The name asked for, as given: it may be no user's.)
            let claimed = match scheme.to_ascii_lowercase().as_str() {
                "basic" => base64::engine::general_purpose::STANDARD
                    .decode(value)
                    .ok()
                    .and_then(|d| String::from_utf8(d).ok())
                    .and_then(|t| t.split_once(':').map(|(u, _)| u.chars().take(128).collect::<String>()))
                    .unwrap_or_default(),
                _ => String::new(),
            };
            // (By the database's folder: two databases of one name are not one.)
            let place = db.config().storage.data_directory.to_string_lossy().into_owned();
            let (written, before) = REFUSALS.lock().refused(&place, &from, Instant::now());
            for (from, more) in before {
                db.audit_event(
                    "",
                    "User",
                    "",
                    format!("{more} more sign-ins refused from {from}, not written one by one"),
                );
            }
            if written {
                db.audit_event(&claimed, "User", &claimed, format!("Sign-in refused ({how}) from {from}"));
            }
            Outcome::Denied(unauthorized(cfg.mode))
        }
    }
}

/// Who a caller of another database's request is in `target` (cross-database
/// MDX and cellset write-back): the user of the same name with the target's
/// group memberships. `None` when the user does not exist there, or when the
/// caller was not authenticated (a database without security) but the target
/// has security.
///
/// A name is the same user in two databases only where the target says so
/// (`Security.TrustUsersOf` names the caller's database): each database
/// has its own users, passwords and identity provider, and whoever may sign
/// in as (or create) a name in one would otherwise be that name in every
/// other, its administrator included (security H5).
pub fn identity_in(
    caller_mode: SecurityMode,
    caller_database: &str,
    caller: &Identity,
    target: &Database,
) -> Option<Identity> {
    let security = crate::config::security(target);
    if security.mode == SecurityMode::None {
        return Some(Identity::system());
    }
    if caller_mode == SecurityMode::None {
        return None;
    }
    if !security.trust_users_of.iter().any(|d| d.eq_ignore_ascii_case(caller_database)) {
        return None;
    }
    Principal::for_user(&target.model(), &caller.user).map(|p| Identity::from_principal(&p))
}

/// Failed Basic logins in a row, by (database, user).
static FAILED_LOGINS: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashMap<(String, String), u32>>> =
    std::sync::LazyLock::new(Default::default);

/// Counts a failed login; past `Security.MaximumLoginAttempts` the account
/// is disabled (an administrator enables it again).
/// Whether a sign-in is the first of its user, from its address, by its
/// means, in five minutes. A client that sends its password with every
/// request and keeps no cookie opens a session each time: each was a line
/// of the audit log (a thousand requests a second, 13 GB a day).
/// Refused sign-ins of an address written to the audit log one by one in a
/// minute; the rest of the minute are counted, and the count written.
const REFUSALS_WRITTEN: u32 = 10;
const REFUSALS_OVER: Duration = Duration::from_secs(60);
/// Addresses whose refusals are counted apart; those past it share a count.
const REFUSING_MOST: usize = 10_000;

/// The refused sign-ins of the last minute, by database and address: a
/// refusal is written to the audit log with the name that was sent, by
/// anyone who can reach the server, so what one address has written in a
/// minute is bounded (a sender of logins grew the log by a line each, of a
/// name of its choosing, for as long as it went on).
#[derive(Default)]
struct Refusals {
    by: HashMap<(String, String), Refused>,
    swept: Option<Instant>,
}

struct Refused {
    since: Instant,
    written: u32,
    more: u64,
}

static REFUSALS: std::sync::LazyLock<Mutex<Refusals>> = std::sync::LazyLock::new(Default::default);

impl Refusals {
    /// Notes a refused sign-in from `from` in the database kept at `place`:
    /// whether it is written to the audit log, and the counts to write of
    /// this database's refusals that were not, minutes that are over (an
    /// address, how many).
    fn refused(&mut self, place: &str, from: &str, now: Instant) -> (bool, Vec<(String, u64)>) {
        let over = |r: &Refused| now.duration_since(r.since) >= REFUSALS_OVER;
        let mut before = Vec::new();
        // (Once a minute: the counts of addresses that sent nothing since.)
        if self.swept.is_none_or(|at| now.duration_since(at) >= REFUSALS_OVER) {
            self.swept = Some(now);
            self.by.retain(|(of, from), r| {
                if !over(r) {
                    return true;
                }
                if r.more > 0 && of == place {
                    before.push((from.clone(), r.more));
                }
                // (Another database's count waits for its next refusal.)
                r.more > 0 && of != place
            });
        }
        let mut key = (place.to_string(), from.to_string());
        if self.by.len() >= REFUSING_MOST && !self.by.contains_key(&key) {
            key.1 = "other addresses".to_string();
        }
        let r = self.by.entry(key).or_insert(Refused { since: now, written: 0, more: 0 });
        if over(r) {
            if r.more > 0 {
                before.push((from.to_string(), r.more));
            }
            *r = Refused { since: now, written: 0, more: 0 };
        }
        let written = r.written < REFUSALS_WRITTEN;
        if written {
            r.written += 1;
        } else {
            r.more += 1;
        }
        (written, before)
    }
}

/// Requests refused for their user's rights, by database and user: written
/// to the audit log as sign-ins refused are, ten a minute by one user one
/// by one and the rest counted (a client that asks again and again for
/// what it may not have would otherwise grow the log a line a request).
static DENIALS: std::sync::LazyLock<Mutex<Refusals>> = std::sync::LazyLock::new(Default::default);

/// Writes a refused request (`403`) to the audit log: who, what was asked
/// (the method and the path, or what was asked for otherwise) and of what.
pub fn audit_refusal(db: &Database, user: &str, method: &str, path: &str) {
    let place = db.config().storage.data_directory.to_string_lossy().into_owned();
    let (written, before) = DENIALS.lock().refused(&place, &user.to_lowercase(), Instant::now());
    for (who, more) in before {
        db.audit_event(&who, "Request", "", format!("{more} more requests of {who} refused, not written one by one"));
    }
    if written {
        let path = path.trim_start_matches('/');
        db.audit_event(user, "Request", path, format!("Refused: {method} {path}"));
    }
}

fn first_sign_in_lately(db: &Database, user: &str, from: &str, how: &str) -> bool {
    type Key = (String, String, String, String);
    static RECENT: std::sync::LazyLock<Mutex<HashMap<Key, Instant>>> = std::sync::LazyLock::new(Default::default);
    const AGAIN_AFTER: Duration = Duration::from_secs(300);
    let now = Instant::now();
    // (By the database's folder: two databases of one name are not one.)
    let place = db.config().storage.data_directory.to_string_lossy().into_owned();
    let key = (place, user.to_lowercase(), from.to_string(), how.to_string());
    let mut recent = RECENT.lock();
    if recent.len() > 10_000 {
        recent.retain(|_, at| now.duration_since(*at) < AGAIN_AFTER);
    }
    match recent.get(&key) {
        Some(at) if now.duration_since(*at) < AGAIN_AFTER => false,
        _ => {
            recent.insert(key, now);
            true
        }
    }
}

fn failed_login(db: &Arc<Database>, user: &str, max: u32) {
    if max == 0 {
        return;
    }
    let n = {
        let mut fails = FAILED_LOGINS.lock();
        let n = fails.entry((db.name().to_lowercase(), user.to_lowercase())).or_insert(0);
        *n += 1;
        *n
    };
    if n >= max {
        // (Never the last administrator: nobody could enable it again, and
        // anybody who knows its name could have it disabled.)
        if only_administrator(&db.model(), user) {
            tracing::warn!(
                database = db.name(),
                user,
                attempts = n,
                "failed logins of the only administrator: not disabled"
            );
            FAILED_LOGINS.lock().remove(&(db.name().to_lowercase(), user.to_lowercase()));
            return;
        }
        match db.execute(vec![Op::UpdateUser {
            name: user.to_string(),
            friendly_name: None,
            password_hash: None,
            enabled: Some(false),
            earlier_kept: 0,
        }]) {
            Ok(_) => {
                tracing::warn!(database = db.name(), user, attempts = n, "account disabled after failed logins");
                db.audit_event(user, "User", user, format!("Disabled after {n} failed sign-ins"));
                FAILED_LOGINS.lock().remove(&(db.name().to_lowercase(), user.to_lowercase()));
            }
            Err(e) => {
                tracing::error!(
                    database = db.name(),
                    user,
                    attempts = n,
                    error = %e,
                    "could not disable account after failed logins"
                );
            }
        }
    }
}

fn basic(db: &Arc<Database>, value: &str, peer: Option<std::net::IpAddr>) -> Option<Identity> {
    let decoded = base64::engine::general_purpose::STANDARD.decode(value).ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (user, password) = text.split_once(':')?;
    let cfg = crate::config::security(db);
    let model = db.model();
    let who = guesser(db, user, peer);
    if held_off(&who) {
        return None;
    }
    match model.user(user) {
        Some(u) => {
            if !u.enabled {
                spend_a_check(password);
                return None;
            }
            let verified = match u.password_hash.as_deref() {
                Some(h) => verify_password(h, password),
                None => {
                    spend_a_check(password);
                    false
                }
            };
            if !verified {
                guessed_wrong(who);
                failed_login(db, &u.name, cfg.maximum_login_attempts);
                return None;
            }
            GUESSES.lock().remove(&who);
            FAILED_LOGINS.lock().remove(&(db.name().to_lowercase(), u.name.to_lowercase()));
            let from = peer.map_or_else(|| "an unknown address".to_string(), |p| p.to_string());
            if !may_sign_in(db, u, Some(&from)) {
                return None;
            }
        }
        // First login of the configured administrator creates it: while
        // the database has no administrator. (The configured password made
        // one again whenever that user was not there, for the life of the
        // installation: after the administrator was renamed or replaced,
        // whoever read the configuration file was one.)
        // (Never with an empty password: anyone would be the administrator
        // until the first one signed in.)
        None if user.eq_ignore_ascii_case(&cfg.admin_user)
            && is_first_password(cfg, password)
            && !model.users().any(|u| u.enabled && Principal::for_user(&model, &u.name).is_some_and(|p| p.admin)) =>
        {
            let ops = vec![Op::CreateUser {
                name: cfg.admin_user.clone(),
                friendly_name: None,
                password_hash: Some(hash_password(password)),
                enabled: true,
            }];
            if db.execute(ops).is_ok() {
                let _ =
                    db.execute(vec![Op::SetUserGroups { user: cfg.admin_user.clone(), groups: vec![ADMIN.into()] }]);
            }
        }
        None => {
            spend_a_check(password);
            guessed_wrong(who);
            return None;
        }
    }
    let model = db.model();
    Principal::for_user(&model, user).map(|p| Identity::from_principal(&p))
}

/// A claim of a token by the name the configuration gives it: the claim of
/// that name, or, where there is none, the one a path of names separated by
/// dots leads to (`realm_access.roles`: the roles inside the claim
/// `realm_access`). The whole name first: a provider's own claims may be
/// named by an address, which has dots of its own.
fn claim<'c>(claims: &'c Value, name: &str) -> Option<&'c Value> {
    if let Some(v) = claims.get(name) {
        return Some(v);
    }
    if !name.contains('.') {
        return None;
    }
    name.split('.').try_fold(claims, |at, part| at.get(part))
}

fn bearer(db: &Arc<Database>, jwks: &Jwks, token: &str) -> Option<Identity> {
    let cfg = crate::config::security(db).oauth.clone()?;
    crate::jwt::install();
    let header = jsonwebtoken::decode_header(token).ok()?;
    // Signed as this server takes tokens to be signed, not as the token
    // says it may be; never with a shared secret (security M9).
    use jsonwebtoken::Algorithm::{HS256, HS384, HS512};
    let algorithm = format!("{:?}", header.alg);
    if matches!(header.alg, HS256 | HS384 | HS512) || !cfg.algorithms.iter().any(|a| a.eq_ignore_ascii_case(&algorithm))
    {
        return None;
    }
    // (Checked at start too: a token is this provider's, for this server,
    // by these two.)
    if cfg.issuer.is_empty() || cfg.audience.is_empty() {
        return None;
    }
    let find = |set: &jsonwebtoken::jwk::JwkSet| -> Option<jsonwebtoken::DecodingKey> {
        let jwk = match &header.kid {
            Some(kid) => set.find(kid)?,
            // Without a key's name, the set's only key: of several, none
            // is the one meant.
            None if set.keys.len() == 1 => set.keys.first()?,
            None => return None,
        };
        if matches!(jwk.algorithm, jsonwebtoken::jwk::AlgorithmParameters::OctetKey(_)) {
            return None;
        }
        jsonwebtoken::DecodingKey::from_jwk(jwk).ok()
    };
    let key = match jwks.load(&cfg, false).ok().and_then(|s| find(&s)) {
        Some(k) => k,
        // Keys rotate: refetch once for an unknown key id.
        None => find(&jwks.load(&cfg, true).ok()?)?,
    };
    let mut validation = jsonwebtoken::Validation::new(header.alg);
    validation.set_issuer(&[cfg.issuer.as_str()]);
    // (A token that is not valid yet is not taken before its time.)
    validation.validate_nbf = true;
    // (The audience is looked at below: a token may name it another way.)
    validation.validate_aud = false;
    let data = jsonwebtoken::decode::<Value>(token, &key, &validation).ok()?;
    let claims = data.claims;
    // For this server: its audience is the token's, or one of the token's
    // several. A token with no audience at all (the access tokens of a
    // provider that names the client they were issued to instead) is for
    // here when that client is the audience configured.
    let for_here = match claims.get("aud") {
        Some(Value::String(a)) => *a == cfg.audience,
        Some(Value::Array(several)) => several.iter().any(|a| a.as_str() == Some(cfg.audience.as_str())),
        Some(_) => false,
        None => claims.get("client_id").and_then(Value::as_str) == Some(cfg.audience.as_str()),
    };
    if !for_here {
        return None;
    }
    let user = claim(&claims, &cfg.username_claim)
        .and_then(Value::as_str)
        .or_else(|| claims.get("sub").and_then(Value::as_str))
        .filter(|u| !u.is_empty())?
        .to_string();
    let token_groups: Vec<String> = match claim(&claims, &cfg.groups_claim) {
        Some(Value::Array(a)) => a.iter().filter_map(|g| g.as_str().map(String::from)).collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    };
    let model = db.model();
    // A user with a password is this database's own: a provider's account
    // of the same name is somebody else (the administrator's, for one).
    if model.user(&user).is_some_and(|u| u.password_hash.is_some()) {
        return None;
    }
    if model.user(&user).is_none() {
        if !cfg.auto_create_users {
            return None;
        }
        let _ = db.execute(vec![Op::CreateUser {
            name: user.clone(),
            friendly_name: None,
            password_hash: None,
            enabled: true,
        }]);
    }
    let model = db.model();
    match model.user(&user) {
        Some(u) if !u.enabled => return None,
        // (The provider's own rules decide whether its account may sign
        // in; the use is noted.)
        Some(u) => note_sign_in(db, u),
        None => {}
    }
    // The reference server groups from }ClientGroups plus the token's groups that exist.
    let mut principal = Principal::for_user(&model, &user)?;
    if let Ok(gdim) = model.dimension(saltydb_core::security::GROUPS) {
        if let Some(gh) = gdim.default_hierarchy() {
            for g in token_groups {
                // (A group given as a path, `/name`, as some providers
                // give theirs: by its name.)
                let found = gdim.lookup_in(gh, &g).or_else(|e| match g.strip_prefix('/') {
                    Some(name) if !name.is_empty() => gdim.lookup_in(gh, name),
                    _ => Err(e),
                });
                if let Ok(id) = found {
                    let name = gdim.element_name(id).to_string();
                    let administers =
                        saltydb_core::security::DEFAULT_GROUPS.iter().any(|d| d.eq_ignore_ascii_case(&name));
                    if administers && !cfg.administrator_groups_from_token {
                        continue;
                    }
                    if !principal.in_group(&name) {
                        principal.groups.push(name);
                    }
                }
            }
        }
    }
    principal.admin = principal.in_group(ADMIN);
    Some(Identity::from_principal(&principal))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A password hashed here verifies with itself and with nothing else,
    /// reads as a password hash, and each hash has its own salt.
    #[test]
    fn a_password_hashed_verifies_with_itself_alone() {
        let h = hash_password("Tide-Pool 7");
        assert!(h.starts_with("$argon2id$") && is_password_hash(&h), "{h}");
        assert!(verify_password(&h, "Tide-Pool 7"));
        assert!(!verify_password(&h, "Tide-Pool 8") && !verify_password(&h, ""));
        assert!(!verify_password("not a hash", "Tide-Pool 7") && !is_password_hash("plain text"));
        assert_ne!(h, hash_password("Tide-Pool 7"), "the same salt twice");
    }

    /// The table of guessers, full, lets go of those that guessed longest
    /// ago and keeps the rest: a hold in force stays. (All went before.)
    #[test]
    fn a_full_table_of_guessers_keeps_the_holds_in_force() {
        let now = std::time::Instant::now();
        let ago = |secs: u64| now.checked_sub(Duration::from_secs(secs)).unwrap();
        let who = |n: usize| -> Guesser { ("db".into(), format!("user{n}"), None) };
        let mut all = std::collections::HashMap::new();
        // Names tried once each, the first the longest ago; one account
        // guessed at twelve times (held off for 128 s) 100 s ago, older
        // than any of them.
        for n in 0..99 {
            all.insert(who(n), Guesses { wrong: 1, last: ago(90 - n as u64 / 2) });
        }
        all.insert(who(1000), Guesses { wrong: 12, last: ago(100) });
        make_room(&mut all, 100);
        assert!((85..=91).contains(&all.len()), "{}", all.len());
        assert!(all.contains_key(&who(1000)), "the hold in force was let go");
        assert!(!all.contains_key(&who(0)) && all.contains_key(&who(98)));
        // Room is made even where every guesser is held off.
        let mut held: std::collections::HashMap<Guesser, Guesses> =
            (0..50).map(|n| (who(n), Guesses { wrong: 14, last: ago(n as u64) })).collect();
        make_room(&mut held, 50);
        assert!(held.len() < 50 && held.contains_key(&who(0)), "{}", held.len());
        // Below the most, nothing goes.
        make_room(&mut held, 50);
        make_room(&mut all, 100);
        assert!(all.len() >= 85);
    }

    /// Refused sign-ins of one address are written one by one up to ten a
    /// minute; the rest are counted, and the count is written with the
    /// first refusal after the minute (from that address or another).
    #[test]
    fn refused_sign_ins_of_a_minute_are_written_up_to_ten() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut r = Refusals::default();
        let mut written = 0;
        for n in 0..500 {
            let (w, before) = r.refused("db", "10.0.0.1", at(n / 10));
            assert!(before.is_empty());
            written += usize::from(w);
        }
        assert_eq!(written, 10);
        // Another address, and another database, are written meanwhile.
        assert_eq!(r.refused("db", "10.0.0.2", at(50)), (true, vec![]));
        assert_eq!(r.refused("other", "10.0.0.1", at(50)), (true, vec![]));
        // After the minute: the count, and the refusal itself.
        assert_eq!(r.refused("db", "10.0.0.1", at(61)), (true, vec![("10.0.0.1".to_string(), 490)]));
        // The count of an address that sends nothing more is written with
        // another's refusal.
        for _ in 0..30 {
            r.refused("db", "10.0.0.3", at(62));
        }
        assert_eq!(r.refused("db", "10.0.0.2", at(200)), (true, vec![("10.0.0.3".to_string(), 20)]));
        assert!(r.by.len() <= 2, "{}", r.by.len());
    }

    #[test]
    fn wrong_passwords_hold_their_sender_off_for_longer_each_time() {
        let secs = |n| hold_after(n).as_secs();
        assert_eq!([secs(0), secs(4), secs(5), secs(6), secs(9)], [0, 0, 1, 2, 16]);
        assert_eq!((secs(14), secs(1000), secs(u32::MAX)), (300, 300, 300));
    }

    #[test]
    fn a_token_for_ages_does_not_expire_at_once() {
        let (_, t) = new_api_token("forever", Some(1e300));
        assert_eq!(t.expires_ms, Some(u64::MAX));
        let (_, t) = new_api_token("week", Some(7.0));
        assert!(t.expires_ms.unwrap() > t.created_ms);
    }

    fn sessions(timeout: Duration) -> Sessions {
        let mut s = Sessions::new(1);
        s.timeout = timeout;
        s
    }

    fn user(name: &str) -> Identity {
        Identity { user: name.into(), groups: Vec::new(), admin: false }
    }

    #[test]
    fn texts_are_compared_whole() {
        assert!(same_text("", ""));
        assert!(same_text("s3cret", "s3cret"));
        for (a, b) in [("s3cret", "s3creT"), ("s3cret", "s3cre"), ("", "x"), ("x", ""), ("abc", "abd\0")] {
            assert!(!same_text(a, b), "{a:?} {b:?}");
        }
    }

    /// A session whose cookie never comes back (a client that sends its
    /// password with every request) is gone after a minute, not the idle
    /// timeout; one whose cookie came back stays (memory audit 22).
    #[test]
    fn a_session_whose_cookie_never_came_back_is_let_go_soon() {
        let s = sessions(Duration::from_secs(3600));
        let once = s.create(user("kim"));
        let kept = s.create(user("kim"));
        assert_eq!(s.get(&kept), Some(user("kim")));
        let later = Instant::now() + UNCONFIRMED_IDLE + Duration::from_secs(1);
        s.open.lock().sweep(s.timeout, s.lifetime, later, true);
        let open = s.open.lock();
        assert!(!open.map.contains_key(&s.decode(&once).unwrap().0));
        assert!(open.map.contains_key(&s.decode(&kept).unwrap().0));
        assert!(open.unconfirmed.is_empty());
    }

    /// A session kept busy ends at its lifetime (`Security.SessionMaxHours`):
    /// refused when it is looked up, swept out, and a credential sent with
    /// every request gets a new one.
    #[test]
    fn a_busy_session_ends_at_its_lifetime() {
        let mut s = sessions(Duration::from_secs(3600));
        s.lifetime = Some(Duration::from_millis(150));
        let token = s.create(user("kim"));
        let (by_key, new) = s.for_credential("key", &user("kim"));
        assert!(new);
        for _ in 0..2 {
            std::thread::sleep(Duration::from_millis(40));
            assert!(s.get(&token).is_some(), "in use, within its lifetime");
            assert_eq!(s.for_credential("key", &user("kim")), (by_key.clone(), false));
        }
        std::thread::sleep(Duration::from_millis(120));
        assert!(s.get(&token).is_none(), "past its lifetime, however busy");
        let (again, new) = s.for_credential("key", &user("kim"));
        assert!(new && again != by_key);
        let later = Instant::now() + Duration::from_secs(1);
        s.open.lock().sweep(s.timeout, s.lifetime, later, true);
        let open = s.open.lock();
        assert!(open.map.is_empty() && open.opened.is_empty() && open.by_credential.is_empty());
        // Without a lifetime, as long as it is used.
        drop(open);
        assert!(Sessions::new(60).with_lifetime(0).lifetime.is_none());
        assert_eq!(Sessions::new(60).with_lifetime(8).lifetime, Some(Duration::from_secs(8 * 3600)));
    }

    #[test]
    fn an_idle_session_ends_though_not_swept_yet() {
        let s = sessions(Duration::from_millis(40));
        let token = s.create(user("kim"));
        assert_eq!(s.get(&token), Some(user("kim")));
        std::thread::sleep(Duration::from_millis(60));
        // (The sweep ran at the lookup above, less than its interval ago.)
        assert!(s.open.lock().map.len() == 1 && s.get(&token).is_none());
        assert!(s.open.lock().map.is_empty(), "the lookup took it out");
        assert!(s.get("not.a.token").is_none());
    }

    /// A session's user gave their credentials when it was opened, and again
    /// with each request that sends them; a request with the cookie alone
    /// does not (`Security.ReauthMinutes`).
    #[test]
    fn credentials_given_again_are_noted_and_a_cookie_is_not_them() {
        let s = sessions(Duration::from_secs(60));
        let minute = Duration::from_secs(60);
        let token = s.create(user("ann"));
        assert!(s.proved_within(&token, minute));
        s.age_proofs(Duration::from_secs(120));
        assert!(!s.proved_within(&token, minute));
        // The cookie alone: still the session, not a proof.
        assert!(s.get(&token).is_some());
        assert!(!s.proved_within(&token, minute));
        s.proved(&token);
        assert!(s.proved_within(&token, minute));
        // A credential sent with every request proves itself each time.
        let (t, _) = s.for_credential("k", &user("bo"));
        s.age_proofs(Duration::from_secs(120));
        assert!(!s.proved_within(&t, minute));
        let (again, opened) = s.for_credential("k", &user("bo"));
        assert!(!opened && again == t);
        assert!(s.proved_within(&t, minute));
        assert!(!s.proved_within("not a token", minute));
    }

    #[test]
    fn a_session_in_use_stays() {
        let s = sessions(Duration::from_millis(150));
        let token = s.create(user("kim"));
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(60));
            assert!(s.get(&token).is_some());
        }
        assert!(s.is_active("KIM") && !s.is_active("lee"));
        s.close(&token);
        assert!(s.get(&token).is_none() && !s.is_active("kim"));
    }

    #[test]
    fn a_credential_sent_with_every_request_has_one_session() {
        let s = sessions(Duration::from_millis(80));
        let (first, opened) = s.for_credential("a", &user("kim"));
        assert!(opened);
        assert_eq!(s.for_credential("a", &user("kim")), (first.clone(), false));
        // Another credential, or the same acting as someone else, is another.
        assert!(s.for_credential("b", &user("kim")).1);
        let (other, opened) = s.for_credential("a", &user("lee"));
        assert!(opened && other != first);
        assert_eq!(s.list().len(), 3);
        // The session is the identity as it is now.
        let mut grown = user("lee");
        grown.groups.push("tide-watchers".into());
        assert_eq!(s.for_credential("a", &grown), (other.clone(), false));
        assert_eq!(s.get(&other), Some(grown));
        // Idle past its time: a new one, and the sweep forgets the old.
        std::thread::sleep(Duration::from_millis(100));
        let (again, opened) = s.for_credential("b", &user("kim"));
        assert!(opened && s.get(&again).is_some());
        assert_eq!(s.list().len(), 1);
        assert_eq!(s.open.lock().by_credential.len(), 1);
        // Closed by an administrator: the next request opens another.
        let number = s.number(&again).unwrap();
        assert!(s.close_number(number) && s.get(&again).is_none());
        assert!(s.for_credential("b", &user("kim")).1);
    }

    #[test]
    fn a_session_token_of_another_server_is_not_one() {
        let (a, b) = (sessions(Duration::from_secs(60)), sessions(Duration::from_secs(60)));
        let token = a.create(user("kim"));
        // Same number, another key.
        b.create(user("kim"));
        assert!(a.get(&token).is_some() && b.get(&token).is_none() && b.number(&token).is_none());
    }

    #[test]
    fn keys_are_fetched_again_for_an_unknown_key_but_not_at_every_token() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("keys.json");
        let set = |kid: &str| format!(r#"{{"keys":[{{"kty":"oct","kid":"{kid}","k":"c2VjcmV0"}}]}}"#);
        let cfg = crate::config::OAuthConfig { jwks_file: Some(file.clone()), ..Default::default() };
        let jwks = Jwks::default();
        assert!(jwks.load(&cfg, false).is_err(), "no file yet");
        std::fs::write(&file, set("one")).unwrap();
        assert!(jwks.load(&cfg, false).unwrap().find("one").is_some());
        std::fs::write(&file, set("two")).unwrap();
        assert!(jwks.load(&cfg, false).unwrap().find("two").is_none(), "kept until a token names an unknown key");
        assert!(jwks.load(&cfg, true).unwrap().find("two").is_some());
        std::fs::write(&file, set("three")).unwrap();
        assert!(jwks.load(&cfg, true).unwrap().find("three").is_none(), "fetched a moment ago");
        *jwks.refetched.lock() = Instant::now().checked_sub(JWKS_REFETCH_EVERY);
        assert!(jwks.load(&cfg, true).unwrap().find("three").is_some());
        assert!(
            Jwks::default().load(&crate::config::OAuthConfig::default(), false).is_err(),
            "neither a file nor a URL"
        );
    }

    #[test]
    fn a_provider_that_does_not_answer_is_not_asked_with_every_token() {
        // (Nothing listens there: refused at once.)
        let cfg = crate::config::OAuthConfig { jwks_url: Some("http://127.0.0.1:9/keys".into()), ..Default::default() };
        let jwks = Jwks::default();
        let first = jwks.load(&cfg, false).unwrap_err();
        let asked = jwks.failed.lock().as_ref().map(|(at, _)| *at).expect("the failure is kept");
        assert_eq!(jwks.load(&cfg, false).unwrap_err(), first);
        assert_eq!(jwks.failed.lock().as_ref().map(|(at, _)| *at), Some(asked), "not asked again a moment later");
        if let Some(earlier) = Instant::now().checked_sub(JWKS_REFETCH_EVERY) {
            jwks.failed.lock().as_mut().unwrap().0 = earlier;
            assert!(jwks.load(&cfg, false).is_err());
            assert!(jwks.failed.lock().as_ref().is_some_and(|(at, _)| *at > earlier), "asked again after a while");
        }
    }

    #[test]
    fn application_tokens_are_kept_as_hashes() {
        let (token, kept) = new_api_token("nightly", Some(1.0));
        assert!(token.starts_with(API_TOKEN_PREFIX) && !kept.hash.contains(&token[API_TOKEN_PREFIX.len()..]));
        assert_eq!(kept.hash, token_hash(&token));
        assert!(kept.expires_ms.is_some_and(|e| e > kept.created_ms));
        let (other, never) = new_api_token("nightly", None);
        assert!(other != token && never.id != kept.id && never.expires_ms.is_none());
    }

    #[test]
    fn passwords() {
        let hash = hash_password("s3cret");
        assert!(verify_password(&hash, "s3cret") && !verify_password(&hash, "S3cret"));
        assert!(!verify_password("not a hash", "s3cret") && !verify_password("", ""));
    }

    /// Regression [Sec-S7]: Basic authentication spends a dummy Argon2 check
    /// (`spend_a_check`) for disabled accounts and passwordless (OAuth) accounts
    /// so response timing does not distinguish them from unknown users.
    #[test]
    fn basic_auth_spends_hash_check_on_disabled_and_passwordless_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::DatabaseConfig::in_dir("auth_timing", dir.path().join("db"));
        cfg.storage.sync_mode = saltydb_core::config::SyncMode::Never;
        cfg.security.mode = crate::config::SecurityMode::Mixed;
        cfg.security.admin_password = "initial-admin-password".into();
        let db = Arc::new(Database::open(cfg.engine()).unwrap());
        db.execute(vec![
            Op::CreateUser {
                name: "disabled_user".into(),
                friendly_name: None,
                password_hash: Some(hash_password("correct-pw-123")),
                enabled: false,
            },
            Op::CreateUser { name: "oauth_user".into(), friendly_name: None, password_hash: None, enabled: true },
        ])
        .unwrap();

        let cred = |u: &str, p: &str| base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"));
        // Warm up DUMMY_HASH LazyLock first so initialization time isn't measured.
        assert!(basic(&db, &cred("nobody_warmup", "pw"), None).is_none());

        for who in ["disabled_user", "oauth_user"] {
            let t0 = Instant::now();
            assert!(basic(&db, &cred(who, "wrong-pw"), None).is_none());
            let elapsed = t0.elapsed();
            // Without spend_a_check, disabled/passwordless return in < 0.2ms;
            // Argon2id check takes >= 3ms even on fast hardware.
            assert!(
                elapsed >= Duration::from_millis(2),
                "{who} returned too fast ({elapsed:?}), leaking account state"
            );
        }
    }
}
