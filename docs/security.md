# Security

SalTyDB follows the TM1 security model: users and groups live in control objects, and rights
come from security cubes. Each database has its own users, groups and settings
(`Databases[].Security` in [configuration.md](configuration.md#databasessecurity)).

## Authentication

| `Mode` | Accepted credentials |
| --- | --- |
| `None` (default) | None needed. Every request runs as an administrator. The server starts with it only on a loopback `BindAddress` (`127.0.0.1`, `::1`, `localhost`), or with `Server.AllowUnauthenticatedAccess` set. |
| `Basic` | `Authorization: Basic base64(user:password)` for TM1 native users. |
| `OAuth` | `Authorization: Bearer <JWT>` from an OAuth 2.0 / OpenID Connect provider (Okta, Entra ID, ...). |
| `Mixed` | Either of the above. |

In every mode but `None`, an application token (`Authorization: Bearer sdb_...`) signs in as the
user it was made for (see [Application tokens](#application-tokens)).

* A request without valid credentials gets `401` with a `WWW-Authenticate` challenge.
* A successful login opens a session and sets the `SalTyDBSessionToken` cookie (`HttpOnly`,
  `SameSite=Strict`).
  Later requests may send only the cookie. TM1 calls its cookie `TM1SessionId`; clients return
  whatever cookie they receive, so the name does not matter to them.
* The cookie holds a JWT (HS256) with the user (`sub`), the session number (`sid`) and the issue
  time (`iat`), signed with a key generated when the server starts (sessions do not survive a
  restart). The server also tracks each session, so a session ends after
  `SessionTimeoutMinutes` idle, after `SessionMaxHours` however busy (when set), through
  `POST ActiveSession/tm1.Close` or `POST Sessions(n)/tm1.Close`, even though its token is still
  validly signed.
* The configured administrator (`AdminUser`, `AdminPassword` or `AdminPasswordHash`) is created at its first login
  while the database has no administrator, and not again afterwards: once it is renamed,
  replaced or deleted, the configured password signs nobody in. Give it as `AdminPasswordHash`
  (`saltydb --hash-password`), sealed, or in the environment. A clear `AdminPassword` in the
  configuration file is taken too: the server hashes it when it starts and writes the file
  again with `AdminPasswordHash` in its place, and does not start where it cannot write the
  file ([configuration](configuration.md#a-password-in-clear-text-in-the-file)); the file held
  the password until then, so change it after the first login. A sealed one left after the
  first login is warned about.
* A login with a name that is no user's takes the time of one with a wrong password (nothing
  tells a name that exists from one that does not), and the configured administrator's first
  password is compared in constant time.
* Without `Server.Tls`, a server that users reach from other machines logs a warning when it
  starts: passwords, tokens and session cookies then travel readable.
* Credentials are checked before the request's body is read, and off the threads that serve
  connections (a password hash is slow by design). A request with the cookie alone is looked up
  in place.
* A session is its user's as the user is now: the groups are read again when users or
  memberships change (an administrator taken out of `ADMIN` is none in a session opened
  before), and the session of a user who is disabled or deleted is closed. A change of a user's
  password closes the user's other sessions; the session that changed it goes on. A request
  already admitted keeps the rights it was admitted with to its end: the requests of a `$batch`
  and a request answered later (`respond-async`) are one request, and what changed reaches the
  session's next request.
* A token sent with every request (an application token, an OAuth token) has one session: its
  requests share it instead of opening one each, so a client that never keeps the cookie does
  not fill the session list. The session is per token and per user acted as.
* `GET Sessions` lists sessions by number with `=User,Threads`; the token is never shown.
* **Re-authentication** (`Security.ReauthMinutes`, off by default): a session whose user gave
  their credentials longer ago than that many minutes may not create, change or delete users
  and groups (a user's own password and name included), change memberships, make application
  tokens, change the elements of `}Clients` or `}Groups`, write the cells or the rules of
  control cubes or delete one (`}ClientGroups`, `}CubeSecurity`, `}ElementSecurity_*`,
  `}CellSecurity_*`, `}ClientProperties` and the like; attribute cubes are not guarded), take a backup or a purge, add, remove or rebalance cluster nodes, or
  `PATCH ActiveConfiguration`. It is answered `401` with a `WWW-Authenticate` challenge; the
  same request with the credentials sent again (`Authorization` beside the cookie) is let
  through and counts as giving them from then on. A session opened by credentials counts as
  given at its opening; a token sent with every request (an application token, an OAuth token)
  gives them with each request. Reads and model changes are not guarded. A process (or chore) such a session runs may not
  make those changes either (`AddClient`, `AssignClientToGroup`, a control cube's cells, ...):
  the run fails with the same `401` and is rolled back. Chores run on their schedule are not
  guarded. Clients made for the reference server ask for the password again only when
  they are told `401`, which is why the setting is opt-in.
* Passwords are stored as Argon2 hashes. `Password` always reads as `null`. A user changes their own
  password and `FriendlyName` (`PATCH ActiveUser` or their `Users('name')`); whether they are enabled, and
  their groups, are for security administrators.
* **Bootstrapping:** the first Basic login as `AdminUser` with the password of `AdminPasswordHash` creates that user
  in the `ADMIN` group. Change the password afterwards (`PATCH Users('Admin')`).

### OAuth / OIDC

* Tokens are verified against the provider's JSON Web Key Set (`JwksUrl`, or `JwksFile` offline).
  Unknown key ids trigger one refetch, so key rotation works; the keys are fetched again at
  most every 30 seconds (anyone can send a token naming an unknown key), so a token signed with
  a key rotated in within 30 seconds of such a fetch is refused until then.
* The server's own calls out (the key set, webhooks, mail over TLS) trust the certificates of
  the operating system's store, a corporate authority installed there included; no list of
  authorities is built in. They go straight to the address: `HTTPS_PROXY` and the like are not
  read.
* `Issuer` and `Audience` must be set: the server does not start in `OAuth` or `Mixed` mode
  without them. A token's issuer must be `Issuer` to the letter (a slash at the end counts).
  Its audience must be `Audience`, or have it among several. A token that names no audience
  at all, as the access tokens of Amazon Cognito do, is taken when its `client_id` is
  `Audience`.
* A token is taken between its times: not before `nbf` where it has one, not after `exp`,
  which it must have (a minute's difference between clocks is allowed for).
* A token is signed with one of `Algorithms` (`RS256` and `ES256` unless configured), never
  with a shared secret. A token that does not name its key is taken only when the set has one
  key.
* The user name comes from `UsernameClaim` (falling back to `sub`). The default, `sub`, is the
  one claim a provider never lets change; a readable name (`preferred_username`, `email`) is one
  some providers let their users change: name it only where the provider does not. A claim inside another is named by a path with dots
  (`realm_access.roles`); a claim whose own name has dots, as the namespaced claims of Auth0
  have, is named whole.
* `AutoCreateUsers` creates unknown users on their first request; they have no password.
* A user with a password is the database's own and signs in with it: a token naming that user
  is refused (in `Mixed` mode a provider's account called `Admin` is not the administrator).
* Token groups (`GroupsClaim`: a list of names, or one name) that exist as TM1 groups are added
  to the user's `}ClientGroups` memberships for that request. Map provider groups to rights by
  creating groups with the same names: the names as the provider sends them, which for
  Microsoft Entra ID are the groups' object ids. A group sent as a path (`/name`, as Keycloak
  sends them) is taken by its name. The four administrator groups (`ADMIN`, `DataAdmin`, `SecurityAdmin`,
  `OperationsAdmin`) are the exception: a claim naming one is passed over unless
  `AdministratorGroupsFromToken` is on, and their members are otherwise set in the database.
  A database in `OAuth` mode gets its first administrator that way (turn the setting on, or
  start in `Mixed` mode and put a provider's user into `ADMIN` as the configured
  administrator).

### Application tokens

A user makes a token for an application (a scheduler, an ETL job, a report server), and the
application signs in with it instead of the user's password:

| Request | What it does |
| --- | --- |
| `POST ActiveUser/saltydb.CreateApiToken` `{"Name": "nightly import", "ExpiresInDays": 90}` | Makes a token (`ExpiresInDays` optional: without it the token does not expire). The answer (`201`) holds `ID`, `Name`, `User`, `Created`, `Expires` and `Token`, the secret, shown this once. |
| `GET ActiveUser/saltydb.ApiTokens` | The user's tokens, without their secrets. |
| `POST ActiveUser/saltydb.RevokeApiToken` `{"ID": "..."}` | Revokes a token (`204`). |

* `Users('name')/...` does the same for another user: for security administrators (`ADMIN`,
  `SecurityAdmin`); to anyone else the user is not there (`404`).
* A token acts as its user, with the user's groups as they are at each request. It stops working
  when it expires, is revoked, or its user is disabled or deleted.
* Tokens are 256 random bits, start with `sdb_` (so they are told apart from OAuth tokens and are
  easy to spot where they should not be), and are stored as SHA-256 hashes on the user's record:
  in the log, checkpoints and replicas, never the token itself.
* Creating and revoking tokens is in the audit log (`Application token 'name' created`).
* So are every start of the server (`Started (version ...)`) and every change of the
  configuration over REST (`PATCH ActiveConfiguration`: who, the value before and after).

### Acting as another user

An administrator (`ADMIN`) or data administrator (`DataAdmin`) may make a request as another
user by naming that user in the
`TM1-Impersonate` header, with the administrator's own credentials (password, OAuth or application
token). The request, and the session it opens, are that user's: object, element and cell security
apply as for the user, and writes are the user's. The server's events log records each one
(`acting as another user`, with the administrator and the user).

| Situation | Answer |
| --- | --- |
| The caller is neither an administrator nor a data administrator (a security or operations administrator is not enough) | `403` "You need to be a (data-)administrator to be able to impersonate another user." |
| The user does not exist | `400` "The user specified in the impersonation request does not exist." |
| The user is an administrator, or disabled; or a security administrator and the caller only a data administrator | `403` "You have insufficient rights to impersonate the user specified!" |
| The header is empty | Ignored |
| A request with the session cookie only | The session's user (the header is read when credentials are sent) |

Who may act as whom, and the answers (plain text), are as the reference server's.

Okta example:

```json
"Security": {
  "Mode": "OAuth",
  "OAuth": {
    "Issuer": "https://example.okta.com/oauth2/default",
    "Audience": "api://saltydb",
    "JwksUrl": "https://example.okta.com/oauth2/default/v1/keys",
    "GroupsClaim": "groups"
  }
}
```

Settings by provider. `Issuer` and `JwksUrl` are the `issuer` and `jwks_uri` of the provider's
discovery document (`<issuer>/.well-known/openid-configuration`); the claims are the ones each
provider's tokens carry unless its administrator maps others. Each row is a test of
`single_sign_on` (`crates/saltydb-server/tests`), which signs tokens of that shape with a
simulated authority. The `UsernameClaim` column is the claim with a readable name where the
provider has one; such a name (Entra ID's `preferred_username`, Keycloak's, an `email`) is one
some providers let their users or administrators change, so leave the default `sub` unless the
provider keeps the name fixed.

| Provider | `Issuer` | Key set under the issuer's host | `UsernameClaim` | `GroupsClaim` | Notes |
| --- | --- | --- | --- | --- | --- |
| Okta (custom authorization server) | `https://<org>.okta.com/oauth2/<server>` | `/oauth2/<server>/v1/keys` | `sub` | `groups` | Groups need a groups claim added to the authorization server |
| Microsoft Entra ID, v2.0 tokens | `https://login.microsoftonline.com/<tenant>/v2.0` | `/<tenant>/discovery/v2.0/keys` | `preferred_username` | `groups` or `roles` | Groups arrive as object ids; a user in more than about 200 groups gets none in the token: use application roles (`roles`) |
| Microsoft Entra ID, v1.0 tokens | `https://sts.windows.net/<tenant>/` | `/<tenant>/discovery/keys` | `upn` | `groups` or `roles` | The issuer ends in a slash |
| Auth0 | `https://<tenant>.auth0.com/` | `/.well-known/jwks.json` | a namespaced claim, e.g. `https://<you>/email` | a namespaced claim | The issuer ends in a slash; `Audience` is the API identifier; without a name claim the user is the subject (`auth0|...`) |
| Keycloak | `https://<host>/realms/<realm>` | `/realms/<realm>/protocol/openid-connect/certs` | `preferred_username` | `groups`, `realm_access.roles` or `resource_access.<client>.roles` | `Audience` needs an audience mapper on the client |
| Google | `https://accounts.google.com` | `/oauth2/v3/certs` (on `www.googleapis.com`) | `email` | none | ID tokens; no groups, so rights are given to users in the database |
| Amazon Cognito | `https://cognito-idp.<region>.amazonaws.com/<pool>` | `/<pool>/.well-known/jwks.json` | `cognito:username` (ID token) or `username` (access token) | `cognito:groups` | `Audience` is the app client id for both kinds of token |
| PingOne | `https://auth.pingone.com/<environment>/as` | `/<environment>/as/jwks` | a mapped name, else `sub` | `groups` (mapped) | |
| OneLogin | `https://<subdomain>.onelogin.com/oidc/2` | `/oidc/2/certs` | `preferred_username` | `groups` | |
| AD FS | `http://<host>/adfs/services/trust` | `/adfs/discovery/keys` | `upn` | `group` (as configured in the claim rules) | The issuer is named with `http`; one group arrives as text, several as a list |

Signature algorithms beyond the default two are listed in `Algorithms`: `RS384`, `RS512`,
`PS256`, `PS384`, `PS512` and `EdDSA` are read. SAML and sign-in by redirect are not part of the
server: a client obtains the token from the provider and sends it.

## Users and groups

* Control dimensions: users are the elements of `}Clients`, groups the elements of `}Groups`.
* Membership is the `}ClientGroups` cube (`}Clients` x `}Groups`). A cell holds the group name
  when the user belongs to the group.
* These objects appear when the first user or group is created, together with `}Cubes` and
  `}Dimensions`. Those two list the database's cubes and dimensions and follow every create and
  delete.
* The cubes that hold the security model (`}ClientGroups`, `}ClientProperties`, `}CubeSecurity`,
  `}DimensionSecurity`, `}ElementSecurity_*`, `}CellSecurity_*`, `}ProcessSecurity`, `}ChoreSecurity`,
  `}ApplicationSecurity`, `}Capabilities`, `}SecurityOverlayGlobal_*`) are read only by `ADMIN` and
  `SecurityAdmin`: for other users they do not exist (not listed, `404`, refused in MDX),
  whatever `}CubeSecurity` says. Other control cubes (attributes, properties) stay readable. A user
  reads their own groups through `ActiveUser/Groups`.
* Built-in groups: `ADMIN`, `DataAdmin`, `SecurityAdmin`, `OperationsAdmin`. They cannot be
  deleted.

| Group | May |
| --- | --- |
| `ADMIN` | Everything; security cubes do not apply. |
| `DataAdmin` | Change the model (dimensions, cubes, rules, views, subsets). |
| `SecurityAdmin` | Manage users, groups and security cubes. |
| `SecurityAdmin` (limits) | The administrators are out of its reach: it cannot put anyone into `ADMIN` or take anyone out, nor change, disable or delete an administrator, set its password or make a token for it (`403`, `ObjectSecurityNoAdminRights`). |
| `OperationsAdmin` | See and cancel everyone's threads and sessions in its database, read the logs (`TransactionLogEntries`, `AuditLogEntries`, `MessageLogEntries`), set the loggers and the configuration that can change. The event log and the loggers are the server's: on a server of several databases only the default database's operators read all of `MessageLogEntries` and set loggers; another database's read the lines that name their database (`database=<name>`). |

### Capabilities

As on the reference server, `}Capabilities` (`}Features` x `}Permissions` x `}Groups`) grants
or takes away features per group, with the cell at permission `EXECUTE`: `GRANT` or `DENY`. A
group's `GRANT` gives the feature; otherwise a group's `DENY` takes it away; an empty cell grants
it. `ADMIN` has every feature. The cube appears with the security objects.

| Feature | Takes away |
| --- | --- |
| `UseSandbox` | Creating sandboxes |
| `Allow Spreading` | Spreading codes written to cells |
| `Consolidation TypeIn Spreading` | Numbers typed into consolidations |
| `ManageDataReservation` | Reserving or releasing for another user (`CubeDataReservation...`) |
| `DataReservationOverride` | Taking over another user's reservation (the force flag) |
| `RunServerExplorer`, `UsePersonalWorkspaceWritebackMode`, `Allow Export as Text` | Kept for clients; nothing on the server |

`}ApplicationSecurity` (`}ApplicationEntries` x `}Groups`) is created too; with no applications
(`Contents('Applications')` is empty) it governs nothing.

### Password policy

`Security.PasswordMinimumLength` refuses shorter passwords (REST `Users`, `AssignClientPassword`,
and an `AdminPassword` in clear text in the configuration file, which stops the start);
it is 12 unless configured. `Security.PasswordDenyCommon` refuses the passwords tried first by
anyone guessing, whatever their length; it is off unless configured. For a deployment under a
password standard turn the deny list on, or better, sign users in through an
identity provider (`OAuth` mode), whose policy, expiry and second factor then apply.
`Security.PasswordHistory` refuses a user's last passwords (the current one among them) wherever
a password is set (REST, `AssignClientPassword`); the earlier ones are kept with the user as
hashes, as many as it asks for and no more. `Security.PasswordMaxAgeDays` refuses a Basic
sign-in with a password set longer ago (an administrator sets a new one).
`Security.MaxInactiveDays` disables, at its next sign-in with a password or an application
token, an account unused for longer: unused means no sign-in (noted at most once a day), no
password set and not made or enabled again in that time. Accounts are judged when they sign
in, so one past the days shows as enabled in `Users` until it tries;
`saltydb.AccessReview` lists each user's `LastActive` and `PasswordSet` for a review. The
only enabled administrator is never refused or disabled by these two (a warning is logged), and
all three are off unless configured.
`Security.PasswordChangeNeedsCurrent` makes a user give their current password to change it, so
that a session someone else got hold of cannot be made theirs for good.
`Security.MaximumLoginAttempts` disables an account after that many failed Basic logins in a row;
an administrator enables it again (`PATCH Users('u') {"Enabled": true}`). The only enabled
administrator is never disabled this way.

Wrong passwords are slowed down whatever the settings. Five in a row for one name from one
address cost nothing; each one after that holds that address off for that name, for 1 second,
then 2, 4 and so on up to 5 minutes, and a login in that time is answered `401` without the
password being looked at (the right one too). A right password, or 15 minutes without a wrong
one, starts the count again. Names that are no user's are counted the same, so the answer does
not tell which names exist. The address is the connection's, or, behind a reverse proxy named
in `Server.TrustedProxies`, the client's address the proxy gives in `X-Forwarded-For` (without
it every user comes from the proxy's address, and one user's guesses hold off everyone's
logins for that name). The header is read only from the proxies named there. Password checks are also
limited to as many at once as the machine has cores.

What a sender of logins can use up is bounded too. Requests with credentials wait for their
check in a line that holds no thread (twice as many are checked at once as the machine has
cores); past 4,096 waiting, a request is answered `503` with `Retry-After`, and requests of
sessions already open are not held up by the line. A refused sign-in is written to the audit
log with the name that was sent, up to ten a minute for one address; the rest of that minute
are counted, and the count is written (`490 more sign-ins refused from 10.0.0.1, not written
one by one`). A request refused for its user's rights (a change of the model by a user who
may not make it, answered `400` as the reference server answers, or a `403`) is written there
too, with the method and the path (`Refused: POST Groups`), ten a minute for one user and the
rest counted. The event log's access line of each request (`saltydb::http`) names its user
(empty before credentials were taken) and the client's address. The table of slowed-down names holds 100,000: full, it lets go of those that
guessed longest ago, and a hold in force stays.

REST resources are described in [rest-api.md](rest-api.md#users-groups-and-sessions).

## Object security

Rights are kept in security cubes, as in TM1. Create them like any other cube and write the rights
as strings: `NONE`, `READ`, `WRITE`, `RESERVE`, `LOCK`, `ADMIN`.

| Cube | Dimensions | Governs |
| --- | --- | --- |
| `}CubeSecurity` | `}Cubes`, `}Groups` | Cubes |
| `}DimensionSecurity` | `}Dimensions`, `}Groups` | Dimensions |
| `}ElementSecurity_<dim>` | `<dim>`, `}Groups` | Elements of `<dim>` (all hierarchies) |

* A user's right is the highest right of any of their groups.
* While a security cube does not exist, everything it would govern is fully accessible. Once it
  exists, an object without an entry for any of the user's groups is `NONE`.
* Control objects (`}...`) that are not listed are readable.

Effect of the rights (checked against the reference server):

| Situation | Result |
| --- | --- |
| Cube or dimension below `READ` | Hidden from collections. Direct access returns `404`. MDX returns `400`, code `65`. |
| Cell write to a cube below `WRITE` | `400`, code `144` |
| Cell write to an element at `READ` | `400`, code `149` |
| Element at `NONE` | Hidden from element lists, MDX sets and cellsets. Direct access and writes return `404`. |
| MDX naming an element at `NONE` | The name is no member: left out of a set, no cell in a tuple, an error as a slicer (as on TM1). |
| MDX naming what is no element | `400` "not found", as on TM1. With `Security.HideUnknownMembers`, for users who are not administrators and in dimensions with element security, it is answered exactly as a hidden element's name, so names cannot be tried to learn which elements exist. A mistyped name is then silent for those users. |
| Model change without `ADMIN` / `DataAdmin` | `400`, code `63` |
| User or group management without `ADMIN` / `SecurityAdmin` | `400`, code `63` |

MDX applies element security after every set is built, so `Members`, `TM1SUBSETALL`, filters and
the axes of a cellset only show readable elements. In a cluster, pushed-down MDX carries the
caller's identity and is filtered the same way on the node that runs it.

Security cubes and memberships are catalog data. In a cluster every node holds them, and they go
through the catalog consensus group.

## Requests from web pages

A browser sends a page's requests with its visitor's session, and reaches a server on the
visitor's network that the page's own site could not. So that a page of another site cannot
change anything through its visitor:

* a request other than `GET`, `HEAD` or `OPTIONS` that names an `Origin` other than the address
  it was sent to is refused (`403`). Programs name none; a browser names the page's with every
  such request. `Server.AllowedOrigins` lists the sites whose pages may (a front end served
  from another address);
* the session cookie is `SameSite=Strict`: a browser does not send it with a request from
  another site at all.

The result of a request answered later (`Prefer: respond-async`) is its sender's: another user
asking for it by its id is told there is none, a user made later under the name of a deleted sender among them. The documents under `Contents('Blobs')` are
listed and read by those who may put them there (`ADMIN`, `DataAdmin`).

## Cell security

`}CellSecurity_<cube>` holds rights per cell for groups: its dimensions are some of the cube's (in
order), then `}Groups`, as on the reference server. For users outside `ADMIN`:
* the most permissive level among the user's groups applies to exactly that cell (an entry on a
  consolidation does not reach its children); cells without an entry are unrestricted;
* `READ` cells are read-only, and `NONE` cells show no value; both report `Updateable`
  268435713, and writes to them fail (`400`, code 149);
* consolidations still include restricted cells;
* rules on the cell security cube work as on any cube.

What a `NONE` cell hides is its value where it is shown, not everything that follows from it, as
on the reference server. A total the user may read includes the cells below it that they may
not: with the other cells of the total readable, the hidden one is the difference. And zero
suppression (`NON EMPTY`, `NonEmpty`, a view's suppressed rows) keeps the row of a hidden cell
that holds a value, its cells shown empty: the user learns that the cell is not zero (every
other expression of a query reads such a cell as empty, see
[compatibility](tm1-compatibility.md#zero-suppression)). Where the first may not be known,
restrict the totals above the cell as well. Where the second may not, keep the user from the
element itself: an element at `NONE` ([object security](#object-security)) is in no set, so it
has no row to keep.

## Security overlays

A security overlay locks cells against writes by users outside `ADMIN` (administrators still
write them), as on the reference server. Processes maintain it:
* `SecurityOverlayCreateGlobalDefault(cube, mask)` creates `}SecurityOverlayGlobal_<cube>` over the
  cube's dimensions the mask (`1:0:1`) picks, plus `}SecurityOverlay`;
* `SecurityOverlayGlobalLockCell(1|0, cube, elements...)` and `SecurityOverlayGlobalLockNode` lock or
  unlock exactly the cell the elements name (a node lock does not reach the node's descendants);
* `SecurityOverlayDestroyGlobalDefault(cube)` removes it.

Writes to a locked cell fail with `400`, code 149.

## Object locks

`Cubes('c')/tm1.Lock`, `Dimensions('d')/tm1.Lock` and `.../Elements('e')/tm1.Lock` lock an object
for the caller until `tm1.Unlock`, as on the reference server. Locks apply to everyone,
administrators and the lock holder included, and to process writes as well as REST writes:
* a locked cube takes no cell writes (`400`, code 146; in a process, a minor error);
* a locked element takes no writes to its cells in any cube (code 149);
* a locked dimension takes no structure changes (code 67); its cubes' cells stay writable;
* locked cells report `Updateable` 268435713.

Locking needs `LOCK` (or `ADMIN`) on the object (`}CubeSecurity`, `}DimensionSecurity`,
`}ElementSecurity_<dim>`); `WRITE` and `RESERVE` answer code 64. Only the holder or an
administrator unlocks (others: code 63); unlocking an unlocked object answers code 248. Locks are
logged, checkpointed and replicated with the catalog, and go away with their object. `RESERVE`
grants what `WRITE` does. The holder of a cube or dimension lock shows in the `LOCK` cell of `}CubeProperties` /
`}DimensionProperties`. These property cubes exist with the other security objects and have the
reference server's properties. SalTyDB acts on `LOCK`, `DATARESERVATIONMODE` (see below) and the
dimension sort properties: `SORTELEMENTSTYPE` (`ByName`, `ByLevel`, `ByHierarchy`, `ByInput`),
`SORTELEMENTSSENSE`, `SORTCOMPONENTSTYPE` (`ByName`) and `SORTCOMPONENTSSENSE` (`ASCENDING` /
`DESCENDING`). As on the reference server, a dimension is sorted at its next structure change
(an element or edge added, removed or changed), not when the property is set. Other values are
stored only (`LOGGING`, for one: every change is always logged). `}HierarchyProperties` (level
names and default members) is described in [mdx.md](mdx.md#level-names-and-default-members).

`}ClientProperties` (`}Clients` x `}ClientProperties`) holds per-user properties:
* `ReadOnlyUser` other than 0: the user writes no cells (`400`, code 179); administrators are exempt;
* `IsDisabled` follows the user's `Enabled` flag both ways (writing one changes the other); a
  disabled user cannot log in (`401`);
* `PasswordLastTimeUpdated` is set when a password is set (`yyyymmddhhmmss`, UTC);
* the other properties are stored only (`PASSWORD` stays empty: passwords are kept as hashes
  elsewhere).

## Data reservations

A user reserves a slice of a cube (an element, or any element, per dimension) with process
functions, as on the reference server, which has no REST resources for them. What a reservation
does depends on the cube's `DATARESERVATIONMODE` in `}CubeProperties`:

| Mode | Effect on writes by users outside `ADMIN` |
| --- | --- |
| empty or `OFF` | None (reservations are still kept). |
| `ALLOWED` | A write into another user's reservation fails (`400`, code 239). |
| `REQUIRED` | A write needs the writer's own reservation (code 238); reservations are exclusive. |
| `REQUIREDSHARED` | A write needs the writer's own reservation (code 238); reservations may overlap. |

Administrators and process writes are not checked. Addresses are one string with an element per
dimension, joined by a delimiter (`'|'` by default; empty for any element), e.g. `'a|'`:
* `CubeDataReservationAcquire(cube, user, force, address[, delimiter])` returns 1, or 0 when
  another user's reservation overlaps (except in `REQUIREDSHARED`); with `force` the overlapping
  reservations are removed instead. Acquiring the same address twice keeps one reservation.
* `CubeDataReservationRelease(cube, user, address[, delimiter])` releases the reservation with
  exactly that address (the user's, or else anyone's) and returns 1, or 0 when there is none.
* `CubeDataReservationReleaseAll(cube, user, address[, delimiter])` releases the user's (empty
  user: everyone's) reservations that lie within the address.
* `CubeDataReservationGet(index, cube, user, delimiter)` gives the index-th reservation (newest
  first; empty user: anyone's) as `yyyymmddhhmmss|user|e1|...` (UTC), or an empty string.
* `CubeDataReservationGetConflicts(index, cube, user, address[, delimiter])` gives the index-th
  reservation of another user overlapping the address, in the same form.

An unknown element is a minor error; an unknown cube or user, or a wrong number of elements, aborts
the run. Reservations are logged, checkpointed and replicated with the catalog, and go away with
their cube or user. A reservation of a consolidation covers the elements beneath it
(for writes and for overlaps with other reservations); `CubeDataReservationReleaseAll` matches
by element name.

## Process security

Processes follow `}ProcessSecurity` (`}Processes` x `}Groups`), as on the reference server:
* `}Processes` lists the processes once security objects exist.
* Users outside `ADMIN` see and run only processes with `READ` for one of their groups. Without
  `}ProcessSecurity`, they see none: other processes answer `404`, as if they did not exist.
* Only `READ` and `NONE` are valid in `}ProcessSecurity` (other values: `400`, code 285).
* Only administrators create, change or delete processes (`400`, codes 63 and 67).
* What a process does is for `ADMIN` and `DataAdmin`: users who may only run it see its name,
  parameters and variables, with empty procedures and a `DataSource` that holds its `Type` alone
  (no file, server or user names).
* A run started by a user outside `ADMIN` may change data and dimensions, but changing security
  (`AddClient`, `DeleteClient`, `AddGroup`, `DeleteGroup`, `AssignClientToGroup`,
  `RemoveClientFromGroup`) aborts it unless the process has `HasSecurityAccess`.

Chores follow `}ChoreSecurity` (`}Chores` x `}Groups`) the same way: users outside `ADMIN` see and
run only chores with `READ`; only administrators change them. A chore's tasks run with the
caller's security access. `ElementSecurityPut` also counts as a security change.

## Private objects

Private views (`Cubes('c')/PrivateViews`) and private subsets
(`Hierarchies('h')/PrivateSubsets`) belong to the user who creates them. They are logged,
checkpointed and replicated with the catalog, and are removed with their user, cube or dimension.
* Any user who can read the cube or dimension may create them.
* Nobody else sees them, administrators included.

## Forgetting a deleted user

A deleted user stays named where their actions were recorded. `POST saltydb.ForgetUser`
`{"Name": "..."}` (full administrators; refused while the user exists, and on a cluster, where
each node keeps its own logs) replaces the name by a stand-in made for the occasion
(`erased-` and ten random hex digits; nothing keeps the two together):

* in the audit log, every file of it: the user of an entry, and the name where it stands alone in
  its description and, in the entries of users and refused requests, its object name (any case
  of letters; not inside a longer name; a cube, dimension or process of the same name keeps its
  own). The chain is made again over the entries and checks whole with `--verify-audit-log`; a
  log whose chain is already broken is not rewritten (that would make what was changed in it
  look whole), and one whose files cannot all be written again is left as it was. The files
  are written aside whole first; a server that stops while they take the old ones' places
  finishes that when it opens the log again (`audit.ndjson.rewriting` marks it). A copy
  of the log taken before (a backup, a log shipper's) still has the name and the old hashes; the
  last line written says how many entries were changed and from which entry the chain was made
  again, without the name.
* in the event log's files (`saltydb-events.ndjson.*`), each line's text values, every file but
  the newest, which the server is writing into: the answer names it as `EventLogLeft`; run the
  action again after the next day's file has started.
* as the author of annotations (`Creator`, the last to change one). The text of an annotation is
  left as it is.

The write-ahead log segments that still name the user (the changes they made, the user made,
their groups, their private views) go with the next checkpoint: `POST saltydb.PurgeDeleted` takes one at once.
Not reached: backups, fault reports already written (`Reporting.Pseudonymize` names users by a
stand-in in new ones), copies of the logs made elsewhere, and the name where a person typed it
into data (a cell, an element, an annotation's text).

## Sending the audit log to a log collector

The server writes its audit log to files and has no network output of its own for it (no syslog,
no collector protocol): an agent on the same machine that follows the files sends them on, over
TLS where the collector takes it, keeps its place across restarts, and never holds the server up.

* The audit log is `audit.ndjson` in the database's data folder, one JSON object a line; a line
  ends with a newline once it is written whole (a line cut short by a stop is taken off when the
  database opens). An entry:

  ```json
  {"id":42,"time":1796000000000,"user":"ann","description":"Signed in with a password from 10.0.0.5","object_type":"User","object_name":"ann","hash":"9f2c...64 hex digits"}
  ```

  `id` counts the entries from 0 across files; `time` is milliseconds since 1970-01-01 UTC;
  `hash` is the SHA-256 chain (`--verify-audit-log`). `object_type` is the kind of thing
  (`Cube`, `Dimension`, `User`, `Group`, `Request`, `Process`, ...).
* Past `Engine.AuditLogMaxMb` the file is renamed `audit-<time>-<id>.ndjson` and a new
  `audit.ndjson` begun: have the agent follow `audit*.ndjson` and track a file across a rename
  by its identity, not its name, so that nothing is sent twice or left out. Files put aside are
  deleted after `Engine.AuditLogKeepDays`: keep it longer than the agent can be behind.
* The event log (`saltydb-events.ndjson.<date>` in the log folder, a file a day) is JSON lines
  too, and is sent the same way where operations want it.
* A copy kept by the collector is also what shows a log changed on the server: compare the
  hash of its last entry with the server's. `saltydb.ForgetUser` rewrites the server's copy; it
  does not reach the collector's.

## Secrets at rest

The server's secret key is a file kept apart from the data: `Server.SecretKeyFile` names it (or
`SALTYDB_SECRET_KEY_FILE`), and a key inside a database's data or backup folder is refused, since
it would travel with every copy of the data. What is sealed with it (ChaCha20-Poly1305) opens with
it only:

* **Process data-source passwords** are sealed as a process is stored, so the model, the
  write-ahead log, checkpoints and backups hold no password; a process reads it clear when it
  runs. Over REST it shows as `********`. Passwords stored in clear before the server had a key
  are sealed when it starts (on a cluster, as each process is saved again). A process whose
  password was sealed with another key stops at its data source and says so.
* **The configuration's secrets** may be written sealed: `echo <secret> | saltydb --seal --config
  saltydb.json` prints `sealed:v1:...` for `Cluster.Secret`, `Reporting.Email.Password`,
  `Reporting.Webhook.Url` and `Headers`, and `Security.AdminPassword`. A file of a secret
  (`PasswordFile`, `SecretFile`, `HeadersFile`, `SALTYDB_ADMIN_PASSWORD_FILE`) may hold a sealed
  first line.
* **Private keys**: `saltydb --seal-file server.key server.key.sealed` seals a TLS private key (the
  server's `Server.Tls.KeyFile`, a node's `Cluster.Tls.KeyFile`) as a whole.

Making a key:

| | |
| --- | --- |
| `saltydb --new-secret-key secret.key` | A portable key: the same file opens on any machine. Keep it to the server's account (mode 600 on Linux; on Linux it can also be given as a systemd credential, `LoadCredential=`, and named under `$CREDENTIALS_DIRECTORY`), and keep a copy of it where only you can read it |
| `saltydb --new-secret-key secret.key --protect` | Windows: the key protected by the system for this machine (Data Protection API). A copy of the file, or a backup of it, opens nowhere else; should the machine be lost, what was sealed with it is entered again |
| `saltydb --protect-secret-key portable.key secret.key` | Windows: a copy of a portable key protected for this machine. Every node of a cluster has the same key (data-source passwords are sealed by the node where the process is saved and opened by every node): make one portable key, protect a copy on each machine, and keep the portable one apart |

### The key in the Linux kernel keyrings

On Linux the key can live in kernel memory instead of a file: `Server.SecretKeyring` names a
`user` key, found in the server's own keyrings, the user's keyring, or the user's persistent
keyring. Nothing on disk then holds it, and it is gone at the next boot, so it is put there at
each start, as the server's user, from where the key really lives:

```ini
[Service]
User=saltydb
# The key sealed to this machine's TPM (systemd-creds encrypt --with-key=tpm2 ...):
LoadCredentialEncrypted=saltydb.key:/etc/saltydb/saltydb.key.cred
ExecStartPre=/bin/sh -c 'saltydb --keyring-add-secret-key - saltydb < "$CREDENTIALS_DIRECTORY/saltydb.key"'
ExecStart=/opt/saltydb/bin/saltydb --config /opt/saltydb/config/saltydb.json
KeyringMode=shared
```

with `"SecretKeyring": "saltydb"` in `Server`. `--keyring-add-secret-key <portable key file> <name>`
reads a portable key from a file, or with `-` from its input (a vault's command line, say);
`--persistent` puts it in the user's persistent keyring, which outlives the user's sessions
(by default three days without use). The key is readable by that user's processes.

Without a key the server works as before, and says at start which processes hold data-source
passwords in clear. A key, once used, is kept: a new one leaves what was sealed with the old one
unopenable (`--new-secret-key` does not overwrite a file).

## Data at rest

The server does not encrypt what it stores. A database's data folder (the transaction log, the
checkpoints, the run files of large cubes, sandboxes, the audit log), a cluster node's consensus
logs and snapshots, backups and the server event log are plain files: whoever reads the disk, or
a copy of it, reads the data. This is by design, to keep the server simple: encryption of data
at rest is the volume's.

Keep the data folders, the backup folder and the log folder on an encrypted volume: BitLocker
on Windows, LUKS (dm-crypt) on Linux, or the disk encryption of a cloud provider or of the
storage itself (encrypted managed disks, self-encrypting drives). The server needs nothing set
for it and does not check for it. Encrypt a backup as well when it is moved off the machine.
A volume's encryption protects a disk that is taken, lost or thrown away, and a snapshot of it
read elsewhere; it does not protect against an account of the running machine that may read
the files, which the file permissions of the folders are for (the server's account and the
machine's administrators only).

What the server does protect in those files, whatever the volume:

* users' passwords are stored as Argon2 hashes, never the passwords;
* the passwords of processes' data sources are sealed with the server's key where it has one,
  and the configuration's secrets and TLS private keys can be written sealed with it
  ([secrets at rest](#secrets-at-rest)); that key is kept apart from the data;
* the audit log is hash-chained, so a change to it shows (`saltydb --verify-audit-log`); it is
  not encrypted.

## Between the nodes of a cluster

The nodes of a cluster send each other the cells, the model and forwarded requests. A cluster
with a node on another machine does not start without TLS between its nodes (`Cluster.Tls`:
both sides show a certificate that names their node, see
[configuration](configuration.md#cluster)); `Cluster.AllowUnencrypted` lets one start without,
for a network only the nodes reach, and the server then logs a warning at every start. A
cluster whose addresses are all this machine's (`127.0.0.1`, `::1`, `localhost`) starts
without either. Every connection between nodes proves the cluster's `Secret` first, with or
without TLS.

## Cryptography and FIPS 140-3

The server's cryptography is not FIPS 140-3 validated. TLS is rustls with the ring provider;
passwords are hashed with argon2; HMAC, SHA-256 and the sealing of secrets are ring's. None of
these runs as a validated module, and the server has no FIPS mode: it is not for a deployment
that requires FIPS 140-3 validated cryptography.

## Not yet supported

* `RESERVE` grants what `WRITE` does.
