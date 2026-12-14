//! What a database is configured with: its storage, engine, security,
//! processes and sharding. (The server's configuration file, which holds
//! these per database beside the server's own sections, is
//! `saltydb_server::config`.) Every field is optional and falls back to the
//! defaults below; unknown fields are rejected so typos are caught at
//! startup instead of being silently ignored.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::name::NameKey;
use crate::{Error, Result};

/// One hosted database.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase", deny_unknown_fields)]
pub struct DatabaseConfig {
    pub name: String,
    pub storage: StorageConfig,
    pub engine: EngineConfig,
    pub sharding: ShardingConfig,
    pub security: SecurityConfig,
    pub processes: ProcessConfig,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        DatabaseConfig {
            name: "SalTyDB".into(),
            storage: StorageConfig::default(),
            engine: EngineConfig::default(),
            sharding: ShardingConfig::default(),
            security: SecurityConfig::default(),
            processes: ProcessConfig::default(),
        }
    }
}

/// When the transaction log is forced to stable storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncMode {
    /// fsync before every commit is acknowledged.
    Always,
    /// Leave flushing to the OS: a power loss can lose acknowledged writes
    /// (a process crash cannot: records are handed to the OS first). For
    /// databases that can be thrown away, as in tests.
    Never,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase", deny_unknown_fields)]
pub struct StorageConfig {
    /// Directory holding this database's checkpoints and transaction log.
    pub data_directory: PathBuf,
    pub sync_mode: SyncMode,
    /// Roll over to a new log segment after this many bytes.
    pub log_segment_bytes: u64,
    /// Write a checkpoint automatically after this many log bytes (0 = never).
    pub checkpoint_after_log_bytes: u64,
    /// Folder backups are written into (`<folder>/<database>/<time>-<position>`).
    pub backup_directory: Option<PathBuf>,
    /// Write a backup this often (0 = only when asked for).
    pub backup_every_hours: u32,
    /// Backups kept in the folder; older ones are removed after a new one.
    pub backup_keep: u32,
}

impl Default for StorageConfig {
    fn default() -> Self {
        StorageConfig {
            data_directory: PathBuf::from("data/SalTyDB"),
            sync_mode: SyncMode::Always,
            log_segment_bytes: 256 * 1024 * 1024,
            checkpoint_after_log_bytes: 1024 * 1024 * 1024,
            backup_directory: None,
            backup_every_hours: 0,
            backup_keep: 7,
        }
    }
}

/// Process execution settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase", deny_unknown_fields)]
pub struct ProcessConfig {
    /// Folder that relative file names of processes (data sources,
    /// `ASCIIOutput`) resolve against. Default: the data directory.
    pub file_directory: Option<PathBuf>,
    /// Deepest nesting of `ExecuteProcess` calls.
    pub max_nesting: usize,
    /// Process error logs kept (oldest are dropped first).
    pub max_error_logs: usize,
    /// A paused debugging session idle this long is aborted (and rolled
    /// back): a paused run holds the database's write lock.
    pub debug_timeout_seconds: u64,
    /// Whether `ExecuteCommand` may start programs on the server (through
    /// the system shell, as the server's own account).
    pub allow_execute_command: bool,
    /// Whether a program `ExecuteCommand` starts has the server's whole
    /// environment, as on the reference server, or only what a shell needs
    /// to find and run programs (`ti::COMMAND_ENVIRONMENT`): the server's
    /// own variables (credentials it was started with among them) are then
    /// not handed to whatever a process starts.
    pub execute_command_inherits_environment: bool,
    /// Whether the file functions of processes (`ASCIIOutput`,
    /// `ASCIIDelete`, `FileExists`, `WildcardFileSearch`,
    /// `RuleLoadFromFile`) and their file data sources may name files
    /// outside `FileDirectory`.
    pub allow_files_outside_directory: bool,
    /// Chores run once when the server starts, before it takes requests
    /// (the reference server's `StartupChores`), in this order.
    pub startup_chores: Vec<String>,
}

impl Default for ProcessConfig {
    fn default() -> Self {
        ProcessConfig {
            file_directory: None,
            max_nesting: 64,
            max_error_logs: 1000,
            debug_timeout_seconds: 600,
            allow_execute_command: true,
            execute_command_inherits_environment: true,
            allow_files_outside_directory: true,
            startup_chores: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase", deny_unknown_fields)]
pub struct EngineConfig {
    /// Maximum number of cached consolidated values per cube.
    pub consolidation_cache_entries: usize,
    /// Require hierarchy-qualified MDX member references
    /// (`[Dim].[Hier].[Member]`). Disable for porting the reference server MDX that uses
    /// `[Dim].[Member]`.
    pub mdx_strict_names: bool,
    /// How long a writer waits for a transaction (a process run, an atomic
    /// batch) that holds a cube it wants to write.
    pub lock_wait_seconds: u64,
    /// How long a cube stays owned by a transaction on another node of a
    /// cluster once that node has stopped renewing its ownership (it died,
    /// or is cut off): a live transaction renews it several times in this
    /// time and owns the cube for as long as it runs.
    pub lock_lease_seconds: u64,
    /// Numeric attributes: a 0 written is kept, and shown among an element's
    /// attributes, where one never written is left out (the reference
    /// server's behaviour, an artefact of how it stores attribute values).
    /// Off: writing 0 clears the value, as writing 0 to any cell does.
    pub keep_numeric_attribute_zeros: bool,
    /// White space at the start and end of a text written to a cell or an
    /// attribute, and of a new element's name, is taken off, as on the
    /// reference server. Off: texts are kept as they were written.
    pub trim_text: bool,
    /// Records model changes (objects created, changed, deleted), sign-ins
    /// and sign-outs in the audit log (`AuditLogEntries`), as the reference
    /// server's `AuditLogOn`. On by default (the reference server's is off).
    pub audit_log: bool,
    /// The audit log's file is put aside (renamed with the time) past this
    /// size, in MB, and a new one begun; the hash chain goes on across them.
    pub audit_log_max_mb: u64,
    /// Files of the audit log put aside are deleted after this many days.
    /// 0: they are kept.
    pub audit_log_keep_days: u32,
    /// Every cell write logs what each cell held before it beside its new
    /// value, so that `TransactionLogEntries` shows `OldValue` (who
    /// changed a cell, and from what, as the reference server's
    /// transaction log). Off by default: each write then reads the cells
    /// it replaces, and the log grows by about as much again.
    pub log_old_values: bool,
    /// Texts compared in MDX (`=`, `<>`, `<`, `<=`, `>`, `>=`, the
    /// `WHEN`s of a `CASE` with an operand) are told apart by case:
    /// `"north" = "North"` is false. On by default. Off: compared without
    /// regard to case, as on the reference server. (Names are found without
    /// regard to case either way, and `Order` sorts without it.)
    pub mdx_case_sensitive: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            consolidation_cache_entries: 1 << 20,
            mdx_strict_names: true,
            lock_wait_seconds: 60,
            lock_lease_seconds: 15,
            keep_numeric_attribute_zeros: false,
            trim_text: false,
            audit_log: true,
            audit_log_max_mb: 100,
            audit_log_keep_days: 0,
            log_old_values: false,
            mdx_case_sensitive: true,
        }
    }
}

/// How requests are authenticated (see docs/security.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SecurityMode {
    /// No authentication: every request runs as an administrator.
    None,
    /// The reference server native users (HTTP Basic, password hashes kept by SalTyDB).
    Basic,
    /// OAuth 2.0 / OpenID Connect bearer tokens (e.g. Okta).
    OAuth,
    /// Both Basic and OAuth bearer tokens.
    Mixed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase", deny_unknown_fields)]
pub struct SecurityConfig {
    pub mode: SecurityMode,
    /// Administrator created on first login when the database has no such
    /// user yet (member of ADMIN).
    pub admin_user: String,
    /// Its initial password (change it after the first login): sealed
    /// (`saltydb --seal`), from `SALTYDB_ADMIN_PASSWORD`, or in clear text
    /// in the configuration file, where the server replaces it by its hash
    /// (`AdminPasswordHash`) when it starts.
    pub admin_password: String,
    /// Its initial password as an Argon2 hash (`saltydb --hash-password`),
    /// instead of `AdminPassword`: the configuration then does not hold
    /// the password itself.
    pub admin_password_hash: String,
    /// Idle minutes before a session (`SalTyDBSessionToken`) expires.
    pub session_timeout_minutes: u64,
    /// Hours a session lasts however busy it is kept (0: as long as it is
    /// used): its user signs in again after that.
    pub session_max_hours: u64,
    /// A user who changes their own password gives the current one too
    /// (`CurrentPassword` beside `Password`): a session taken over by
    /// someone else then cannot be made the taker's for good. Off: as the
    /// reference server, whose clients send the new password alone.
    pub password_change_needs_current: bool,
    #[serde(rename = "OAuth")]
    pub oauth: Option<OAuthConfig>,
    /// Shortest password accepted (0: any), as the reference server's
    /// `PasswordMinimumLength`. 12 by default, as password standards ask
    /// (the reference server's 0 lets one letter be a password).
    pub password_minimum_length: usize,
    /// Refuse the passwords tried first by anyone guessing (`password`,
    /// `123456`, `qwerty` and their like: see
    /// `security::common_password`), whatever their length.
    pub password_deny_common: bool,
    /// Failed Basic logins in a row after which an account is disabled
    /// (0: never), as the reference server's `MaximumLoginAttempts`.
    pub maximum_login_attempts: u32,
    /// Days a password lasts (0: for good): a Basic sign-in with an older
    /// one is refused until an administrator sets a new one (the only
    /// administrator is let in).
    pub password_max_age_days: u32,
    /// How many of a user's last passwords, the current one included, a
    /// new one may not be (0: none is asked about; 1: the current one; at
    /// most 24). The earlier ones are kept as hashes.
    pub password_history: u32,
    /// Days without a sign-in after which an account is disabled at its
    /// next sign-in with a password or an application token (0: never; the
    /// only administrator never). Counted from the last sign-in, the
    /// password last set, the account made or enabled again, whichever
    /// came last.
    pub max_inactive_days: u32,
    /// Minutes since its user last gave their credentials within which a
    /// session may change users, groups, security cells or tokens, take a
    /// backup or a purge, or change the configuration (0: any time). A
    /// request that sends the credentials again always may.
    pub reauth_minutes: u64,
    /// A query that names a member no element has is answered, for a user
    /// elements of that dimension may be hidden from, as one naming a
    /// hidden element (the name is no member), not with an error: by
    /// which of the two a name was answered, the user learned which names
    /// are elements they may not see. Off: as the reference server (and a
    /// mistyped name is an error for everyone).
    pub hide_unknown_members: bool,
    /// The databases of this server whose signed-in users are taken here
    /// for the users of the same names (queries and cell writes that reach
    /// this database from a request to one of them). Users, passwords and
    /// identity providers are each database's own: a name signed in to
    /// another database is nobody here unless that database is listed.
    pub trust_users_of: Vec<String>,
}

/// The most passwords `Security.PasswordHistory` may remember (each earlier
/// one is a hash of about a hundred bytes kept with its user, and checking
/// a new password against one takes as long as a sign-in).
pub const MOST_PASSWORDS_REMEMBERED: u32 = 24;

impl Default for SecurityConfig {
    fn default() -> Self {
        SecurityConfig {
            mode: SecurityMode::None,
            admin_user: "Admin".into(),
            admin_password: String::new(),
            admin_password_hash: String::new(),
            session_timeout_minutes: 60,
            session_max_hours: 0,
            password_change_needs_current: false,
            oauth: None,
            password_minimum_length: 12,
            password_deny_common: false,
            maximum_login_attempts: 0,
            password_max_age_days: 0,
            password_history: 0,
            max_inactive_days: 0,
            reauth_minutes: 0,
            hide_unknown_members: false,
            trust_users_of: Vec::new(),
        }
    }
}

/// Bearer token validation (RS256 / ES256 JWTs).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase", deny_unknown_fields)]
pub struct OAuthConfig {
    /// Expected `iss` (e.g. `https://example.okta.com/oauth2/default`).
    pub issuer: String,
    /// Expected `aud`: the token's audience, or one of its several. A
    /// token with no `aud` is for here when its `client_id` is this.
    pub audience: String,
    /// JSON Web Key Set URL (fetched at start and when an unknown key id
    /// appears).
    pub jwks_url: Option<String>,
    /// Or a local JWKS file.
    pub jwks_file: Option<std::path::PathBuf>,
    /// Claim holding the user name (the token's `sub` where it has none).
    /// `sub` by default: the subject is the one a provider never lets
    /// change, where a name a user can change would sign them in as
    /// another user.
    /// A claim inside another is named by a path with dots
    /// (`realm_access.roles`).
    pub username_claim: String,
    /// Claim holding group names: a list, or one name (mapped to the
    /// reference server groups of the same name; a name given as a path,
    /// `/name`, by the name). Named by a path with dots where it lies
    /// inside another claim.
    pub groups_claim: String,
    /// Create unknown users on first login.
    pub auto_create_users: bool,
    /// The signature algorithms a token may be signed with. Symmetric ones
    /// (`HS256`, ...) are never taken, listed or not: the keys are
    /// published.
    pub algorithms: Vec<String>,
    /// Whether a token's group claim may put its user in `ADMIN`,
    /// `DataAdmin`, `SecurityAdmin` or `OperationsAdmin`. Off: those are
    /// given here, by an administrator, and a claim naming one is passed
    /// over (whoever names groups at the provider would administer this
    /// database).
    pub administrator_groups_from_token: bool,
}

impl Default for OAuthConfig {
    fn default() -> Self {
        OAuthConfig {
            issuer: String::new(),
            audience: String::new(),
            jwks_url: None,
            jwks_file: None,
            username_claim: "sub".into(),
            groups_claim: "groups".into(),
            auto_create_users: true,
            algorithms: vec!["RS256".into(), "ES256".into()],
            administrator_groups_from_token: false,
        }
    }
}

/// See [`ShardingConfig::executors`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutorMode {
    Auto,
    Dedicated,
    Inline,
}

/// How a database spreads its cubes over shards (see `docs/design/sharding.md`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase", deny_unknown_fields)]
pub struct ShardingConfig {
    /// Number of shards new cubes are spread over (0 = one per NUMA node).
    pub shards: u32,
    /// Where shard work runs: `Auto` (dedicated worker threads pinned to the
    /// shard's NUMA node on multi-node machines, the caller's thread
    /// otherwise), `Dedicated` (always pinned worker threads) or `Inline`.
    pub executors: ExecutorMode,
    /// Worker threads per pinned shard (0 = the node's CPUs divided by the
    /// shards on that node).
    pub threads_per_shard: usize,
    /// Runtime role in a cluster (set by the server from `Cluster`, never
    /// read from the configuration file).
    #[serde(skip)]
    pub role: Option<ClusterRole>,
}

/// This node's part of a clustered database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterRole {
    /// This node's number in the cluster (1-based; it prefixes the ids of
    /// the transactions begun here, so cube owners are distinct cluster-wide).
    pub node: u64,
    /// Shards whose cell data lives here.
    pub local_shards: Vec<u32>,
    /// Whether this node owns the catalog.
    pub catalog: bool,
    /// Whether a replica of a shard serves reads here once it has applied
    /// the writes this node has seen committed (otherwise only the leader).
    pub follower_reads: bool,
}

/// A node of a cluster as the cluster knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberNode {
    /// Consensus node id (never reused).
    pub id: u64,
    pub name: String,
    /// Peer protocol address.
    pub address: String,
}

/// The nodes of a cluster and where each shard's replicas are: catalog
/// state (`Op::SetClusterMembership`), so a node that joins or leaves is
/// known everywhere; the configuration file only seeds it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ClusterMembership {
    pub nodes: Vec<MemberNode>,
    /// Per shard, the ids of the nodes holding it (the first leads it at
    /// first).
    pub shards: Vec<Vec<u64>>,
}

impl ClusterMembership {
    pub fn node(&self, id: u64) -> Option<&MemberNode> {
        self.nodes.iter().find(|n| n.id == id)
    }

    pub fn id_of(&self, name: &str) -> Option<u64> {
        self.nodes.iter().find(|n| n.name == name).map(|n| n.id)
    }

    /// Shards a node holds.
    pub fn shards_of(&self, id: u64) -> Vec<u32> {
        (0..self.shards.len() as u32).filter(|s| self.shards[*s as usize].contains(&id)).collect()
    }
}

impl Default for ShardingConfig {
    fn default() -> Self {
        ShardingConfig { shards: 0, executors: ExecutorMode::Auto, threads_per_shard: 0, role: None }
    }
}

impl DatabaseConfig {
    /// A database storing its files under `dir` (handy for tests).
    pub fn in_dir(name: &str, dir: impl Into<PathBuf>) -> Self {
        let mut c = DatabaseConfig { name: name.into(), ..Default::default() };
        c.storage.data_directory = dir.into();
        c
    }

    pub fn validate(&self) -> Result<()> {
        if self.name.is_empty()
            || self.name.len() > 64
            || !self.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(Error::Config(format!(
                "database name {:?} must be 1-64 ASCII letters, digits, '_' or '-'",
                self.name
            )));
        }
        if NameKey::new(&self.name).as_str() == "api" {
            return Err(Error::Config("'api' is reserved and cannot be a database name".into()));
        }
        if self.storage.log_segment_bytes < 4096 {
            return Err(Error::Config("Storage.LogSegmentBytes must be at least 4096".into()));
        }
        if self.security.password_history > MOST_PASSWORDS_REMEMBERED {
            return Err(Error::Config(format!("Security.PasswordHistory is at most {MOST_PASSWORDS_REMEMBERED}")));
        }
        if !self.security.admin_password.is_empty() && !self.security.admin_password_hash.is_empty() {
            return Err(Error::Config("Security takes AdminPassword or AdminPasswordHash, not both".into()));
        }
        // A token is this provider's, and meant for this server, by its
        // issuer and audience: without them any token signed by a key of
        // the set signs in (with a provider of many tenants, any tenant's).
        if matches!(self.security.mode, SecurityMode::OAuth | SecurityMode::Mixed) {
            if let Some(o) = &self.security.oauth {
                if o.issuer.is_empty() || o.audience.is_empty() {
                    return Err(Error::Config(format!(
                        "database {:?}: Security.OAuth.Issuer and Security.OAuth.Audience must both be set",
                        self.name
                    )));
                }
            }
        }
        Ok(())
    }
}
