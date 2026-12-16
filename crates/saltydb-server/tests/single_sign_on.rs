//! Single sign-on with bearer tokens, against a simulated authority: an
//! HTTP server of the test's own that publishes a discovery document and a
//! key set where an identity provider publishes its own, and signs tokens
//! with the claims that provider puts in them. One profile per provider in
//! common use (the addresses are made up; the layout of the paths and the
//! names and shapes of the claims are the providers').
//!
//! The server under test takes a token as a resource server does: it never
//! sends anyone to the authority to sign in, it checks what a client
//! brings (signature against the published keys, issuer, audience, times)
//! and takes the user's name and groups from the claims the configuration
//! names.

use saltydb_server::schema_alias;

use saltydb_server::testkit::http::{self, Answered};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;

use base64::Engine;
use jsonwebtoken::{Algorithm, EncodingKey};
use parking_lot::Mutex;
use saltydb_server::config::{OAuthConfig, SecurityMode};
use saltydb_server::Registry;
use serde_json::{json, Value};

const ADMIN_PASSWORD: &str = "admin-pw";
/// The group the tests give a right to, and the dimension it may read.
const GROUP: &str = "tide-watchers";
const DIMENSION: &str = "Keel";

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

// ----- the simulated authority -----

/// An HTTP server that answers `GET` with the documents published on it,
/// and counts how often each was asked for.
struct Authority {
    url: String,
    pages: Arc<Mutex<HashMap<String, String>>>,
    asked: Arc<Mutex<HashMap<String, usize>>>,
}

impl Authority {
    fn start() -> Authority {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let pages: Arc<Mutex<HashMap<String, String>>> = Arc::default();
        let asked: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
        let (served, counted) = (pages.clone(), asked.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() {
                    continue;
                }
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                *counted.lock().entry(path.clone()).or_default() += 1;
                let (status, body) = match served.lock().get(&path) {
                    Some(body) => ("200 OK", body.clone()),
                    None => ("404 Not Found", String::new()),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Authority { url, pages, asked }
    }

    fn publish(&self, path: &str, body: &Value) {
        self.pages.lock().insert(path.to_string(), body.to_string());
    }

    fn withdraw(&self, path: &str) {
        self.pages.lock().remove(path);
    }

    fn asked(&self, path: &str) -> usize {
        self.asked.lock().get(path).copied().unwrap_or(0)
    }

    /// Publishes a provider's discovery document and key set where the
    /// provider has them, and gives the address of the key set as an
    /// administrator finds it: in the discovery document.
    fn publish_provider(&self, issuer: &str, jwks_path: &str, keys: &[Value]) -> String {
        let issuer_path = issuer.split_once("://").and_then(|(_, rest)| rest.split_once('/')).map_or("", |(_, p)| p);
        let discovery =
            format!("/{}/.well-known/openid-configuration", issuer_path.trim_end_matches('/')).replace("//", "/");
        self.publish(
            &discovery,
            &json!({
                "issuer": issuer,
                "jwks_uri": format!("{}{jwks_path}", self.url),
                "authorization_endpoint": format!("{}/authorize", self.url),
                "token_endpoint": format!("{}/token", self.url),
                "response_types_supported": ["code"],
                "subject_types_supported": ["public"],
                "id_token_signing_alg_values_supported": ["RS256"],
            }),
        );
        self.publish(jwks_path, &json!({ "keys": keys }));
        let found: Value = serde_json::from_str(
            &http::get(&format!("{}{discovery}", self.url)).call().unwrap().into_string().unwrap(),
        )
        .unwrap();
        assert_eq!(found["issuer"], json!(issuer));
        found["jwks_uri"].as_str().unwrap().to_string()
    }
}

// ----- keys -----

/// A signing key and what its authority publishes of it.
struct Key {
    kid: String,
    signing: EncodingKey,
    jwk: Value,
}

/// The authority's RSA key (a test key, kept beside the tests), or one
/// that is not the authority's.
fn rsa(kid: &str, of_the_authority: bool) -> Key {
    let (pem, jwk): (&[u8], &str) = if of_the_authority {
        (include_bytes!("data/sso/authority-rsa.pem"), include_str!("data/sso/authority-rsa.jwk.json"))
    } else {
        (include_bytes!("data/sso/stranger-rsa.pem"), include_str!("data/sso/stranger-rsa.jwk.json"))
    };
    let mut jwk: Value = serde_json::from_str(jwk).unwrap();
    jwk["kid"] = json!(kid);
    jwk["use"] = json!("sig");
    Key { kid: kid.into(), signing: EncodingKey::from_rsa_pem(pem).unwrap(), jwk }
}

fn ec(kid: &str) -> Key {
    use ring::signature::KeyPair;
    let rng = ring::rand::SystemRandom::new();
    let alg = &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING;
    let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
    let pair = ring::signature::EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng).unwrap();
    let point = pair.public_key().as_ref();
    let jwk = json!({ "kty": "EC", "crv": "P-256", "use": "sig", "kid": kid, "x": b64(&point[1..33]), "y": b64(&point[33..]) });
    Key { kid: kid.into(), signing: EncodingKey::from_ec_der(pkcs8.as_ref()), jwk }
}

fn ed(kid: &str) -> Key {
    use ring::signature::KeyPair;
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
    let jwk = json!({ "kty": "OKP", "crv": "Ed25519", "use": "sig", "kid": kid, "x": b64(pair.public_key().as_ref()) });
    Key { kid: kid.into(), signing: EncodingKey::from_ed_der(pkcs8.as_ref()), jwk }
}

fn token(alg: Algorithm, key: &Key, claims: &Value) -> String {
    saltydb_server::jwt::install();
    let mut header = jsonwebtoken::Header::new(alg);
    header.kid = Some(key.kid.clone());
    format!("Bearer {}", jsonwebtoken::encode(&header, claims, &key.signing).unwrap())
}

// ----- the server under test -----

struct Answer {
    status: u16,
    challenge: Option<String>,
    text: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }
}

fn send(base: &str, auth: &str, method: &str, path: &str, body: Value) -> Answer {
    let text = (!body.is_null()).then(|| body.to_string());
    let headers = [("Content-Type", "application/json"), ("Authorization", auth)];
    let r = http::send(method, &format!("{base}/{path}"), &headers, text.as_deref().map(str::as_bytes));
    let r = match r {
        Ok(r) => r,
        Err(e) => panic!("{e}"),
    };
    Answer {
        status: r.code(),
        challenge: r.header("WWW-Authenticate").map(String::from),
        text: r.into_string().unwrap_or_default(),
    }
}

/// A database that takes passwords and the tokens `oauth` describes, with
/// a dimension only the members of `groups` (made here) may read.
struct Site {
    base: String,
    admin: String,
    _registry: Arc<Registry>,
    _dir: tempfile::TempDir,
}

impl Site {
    fn start(mode: SecurityMode, oauth: OAuthConfig, groups: &[&str]) -> Site {
        let dir = tempfile::tempdir().unwrap();
        let served = saltydb_server::testkit::serve_database("db", dir.path(), |c| {
            c.security.admin_password = ADMIN_PASSWORD.into();
            c.security.mode = mode;
            c.security.oauth = Some(oauth);
        });
        let admin =
            format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("Admin:{ADMIN_PASSWORD}")));
        let site = Site { base: served.api(), admin, _registry: served.registry, _dir: dir };
        if mode == SecurityMode::Mixed {
            let ok = |a: Answer| assert!(a.status < 300, "{} {}", a.status, a.text);
            ok(site.as_admin(
                "POST",
                "Dimensions",
                json!({ "Name": DIMENSION, "Hierarchies": [{ "Name": DIMENSION, "Elements": [{ "Name": "k1" }] }] }),
            ));
            ok(site.as_admin(
                "POST",
                "Cubes",
                json!({ "Name": "}DimensionSecurity", "Dimensions@odata.bind": ["Dimensions('}Dimensions')", "Dimensions('}Groups')"] }),
            ));
            for g in groups {
                ok(site.as_admin("POST", "Groups", json!({ "Name": g })));
                ok(site.as_admin(
                    "POST",
                    concat!("Cubes('%7DDimensionSecurity')/", schema_alias!(), ".UpdateCells"),
                    json!({ "Updates": [{ "Tuple": [DIMENSION, g], "Value": "READ" }] }),
                ));
            }
        }
        site
    }

    fn as_admin(&self, method: &str, path: &str, body: Value) -> Answer {
        send(&self.base, &self.admin, method, path, body)
    }

    /// The status a token signs in with, and the user it signs in as.
    fn who(&self, auth: &str) -> (u16, Value) {
        let a = send(&self.base, auth, "GET", "ActiveUser?$select=Name", Value::Null);
        (a.status, a.json()["Name"].clone())
    }

    /// Whether the token's user may read the dimension kept for the group.
    fn reads_the_dimension(&self, auth: &str) -> bool {
        match send(&self.base, auth, "GET", &format!("Dimensions('{DIMENSION}')?$select=Name"), Value::Null).status {
            200 => true,
            404 => false,
            other => panic!("status {other}"),
        }
    }
}

// ----- the providers -----

/// A provider as its tokens and addresses are laid out.
struct Provider {
    name: &'static str,
    issuer: &'static str,
    /// Where it publishes its keys.
    jwks_path: &'static str,
    /// What the database is configured with for it.
    audience: &'static str,
    username_claim: &'static str,
    groups_claim: &'static str,
    /// The group as the provider names it in a token, and as it is named
    /// here.
    group_sent: &'static str,
    group_here: &'static str,
    /// The user a token is issued to, and the name it signs in under.
    account: &'static str,
    signs_in_as: &'static str,
    /// The claims of a token for `account`, a member of `groups`.
    claims: fn(&Provider, &[&str]) -> Value,
}

const TENANT: &str = "6f1d0c9e-2b7a-4e55-9a31-0d5c8e2f7b14";
const ENTRA_GROUP: &str = "b3c7e1a2-58d4-4f0b-8c6e-91a2d3f4b5c6";

fn times() -> (u64, u64) {
    (now() - 5, now() + 3600)
}

fn providers() -> Vec<Provider> {
    vec![
        // Okta, a custom authorization server: the subject is the sign-in
        // name; groups come from a claim the administrator adds.
        Provider {
            name: "Okta",
            issuer: "https://dev-204177.okta.test/oauth2/default",
            jwks_path: "/oauth2/default/v1/keys",
            audience: "api://default",
            username_claim: "sub",
            groups_claim: "groups",
            group_sent: GROUP,
            group_here: GROUP,
            account: "dana@harbor.example.test",
            signs_in_as: "dana@harbor.example.test",
            claims: |p, groups| {
                let (iat, exp) = times();
                json!({ "ver": 1, "jti": "AT.x7Lk", "iss": p.issuer, "aud": p.audience, "iat": iat, "exp": exp,
                    "cid": "0oa1b2c3d4", "uid": "00u9z8y7x6", "scp": ["openid", "profile"], "auth_time": iat,
                    "sub": p.account, "groups": groups })
            },
        },
        // Microsoft Entra ID, version 2 tokens: groups are object ids.
        Provider {
            name: "Microsoft Entra ID (v2.0)",
            issuer: "https://login.microsoftonline.test/6f1d0c9e-2b7a-4e55-9a31-0d5c8e2f7b14/v2.0",
            jwks_path: "/6f1d0c9e-2b7a-4e55-9a31-0d5c8e2f7b14/discovery/v2.0/keys",
            audience: "2d4c6e80-13f5-4a7b-9c0d-e1f2a3b4c5d6",
            username_claim: "preferred_username",
            groups_claim: "groups",
            group_sent: ENTRA_GROUP,
            group_here: ENTRA_GROUP,
            account: "dana@harbor.example.test",
            signs_in_as: "dana@harbor.example.test",
            claims: |p, groups| {
                let (iat, exp) = times();
                json!({ "ver": "2.0", "iss": p.issuer, "aud": p.audience, "iat": iat, "nbf": iat, "exp": exp,
                    "tid": TENANT, "oid": "9a8b7c6d-5e4f-4a3b-2c1d-0e9f8a7b6c5d", "sub": "AAAAAAAAAAAAAAAAAAAAAIkzqFVrSaSaFHy782bbtaQ",
                    "azp": "7e6d5c4b-3a29-4180-9f8e-7d6c5b4a3928", "azpacr": "0", "scp": "access_as_user",
                    "name": "Dana Wharf", "preferred_username": p.account, "groups": groups })
            },
        },
        // Microsoft Entra ID, version 1 tokens: the name is `upn`, and
        // application roles stand for groups.
        Provider {
            name: "Microsoft Entra ID (v1.0)",
            issuer: "https://sts.windows.test/6f1d0c9e-2b7a-4e55-9a31-0d5c8e2f7b14/",
            jwks_path: "/6f1d0c9e-2b7a-4e55-9a31-0d5c8e2f7b14/discovery/keys",
            audience: "api://2d4c6e80-13f5-4a7b-9c0d-e1f2a3b4c5d6",
            username_claim: "upn",
            groups_claim: "roles",
            group_sent: GROUP,
            group_here: GROUP,
            account: "dana@harbor.example.test",
            signs_in_as: "dana@harbor.example.test",
            claims: |p, groups| {
                let (iat, exp) = times();
                json!({ "ver": "1.0", "iss": p.issuer, "aud": p.audience, "iat": iat, "nbf": iat, "exp": exp,
                    "tid": TENANT, "oid": "9a8b7c6d-5e4f-4a3b-2c1d-0e9f8a7b6c5d", "sub": "kR3m", "appid": "7e6d5c4b",
                    "unique_name": p.account, "upn": p.account, "scp": "user_impersonation", "roles": groups })
            },
        },
        // Auth0: the issuer ends in a slash, an access token has two
        // audiences, and anything of the tenant's own is in claims named
        // by an address.
        Provider {
            name: "Auth0",
            issuer: "https://harbor.eu.auth0.test/",
            jwks_path: "/.well-known/jwks.json",
            audience: "https://cubes.example.test/api",
            username_claim: "https://cubes.example.test/email",
            groups_claim: "https://cubes.example.test/groups",
            group_sent: GROUP,
            group_here: GROUP,
            account: "dana@harbor.example.test",
            signs_in_as: "dana@harbor.example.test",
            claims: |p, groups| {
                let (iat, exp) = times();
                json!({ "iss": p.issuer, "sub": "auth0|65f0c2a9d1e84b0071a3c5e2",
                    "aud": [p.audience, "https://harbor.eu.auth0.test/userinfo"], "iat": iat, "exp": exp,
                    "azp": "Zk3pQ9", "scope": "openid profile email", "permissions": ["read:cubes"],
                    "https://cubes.example.test/email": p.account, "https://cubes.example.test/groups": groups })
            },
        },
        // Keycloak: groups are paths, and the audience a list.
        Provider {
            name: "Keycloak",
            issuer: "https://sso.example.test/realms/harbor",
            jwks_path: "/realms/harbor/protocol/openid-connect/certs",
            audience: "cubes",
            username_claim: "preferred_username",
            groups_claim: "groups",
            group_sent: "/tide-watchers",
            group_here: GROUP,
            account: "dana",
            signs_in_as: "dana",
            claims: |p, groups| {
                let (iat, exp) = times();
                json!({ "iss": p.issuer, "aud": [p.audience, "account"], "iat": iat, "exp": exp, "typ": "Bearer",
                    "jti": "0c1d", "sub": "f:3b1c:dana", "azp": "cubes-client", "session_state": "5e6f", "acr": "1",
                    "realm_access": { "roles": ["offline_access", "uma_authorization"] },
                    "resource_access": { "account": { "roles": ["view-profile"] } },
                    "scope": "openid email profile", "email_verified": true, "preferred_username": p.account,
                    "email": "dana@harbor.example.test", "groups": groups })
            },
        },
        // Google: an ID token names the user by e-mail and carries no
        // groups.
        Provider {
            name: "Google",
            issuer: "https://accounts.google.test",
            jwks_path: "/oauth2/v3/certs",
            audience: "407408718192-abc123def456.apps.googleusercontent.test",
            username_claim: "email",
            groups_claim: "groups",
            group_sent: "",
            group_here: GROUP,
            account: "dana@harbor.example.test",
            signs_in_as: "dana@harbor.example.test",
            claims: |p, _| {
                let (iat, exp) = times();
                json!({ "iss": p.issuer, "azp": p.audience, "aud": p.audience, "sub": "110169484474386276334",
                    "hd": "harbor.example.test", "email": p.account, "email_verified": true, "at_hash": "HK6E_P6D",
                    "name": "Dana Wharf", "iat": iat, "exp": exp })
            },
        },
        // Amazon Cognito, an ID token: its own claims are prefixed.
        Provider {
            name: "Amazon Cognito (ID token)",
            issuer: "https://cognito-idp.eu-west-1.amazonaws.test/eu-west-1_Ab12Cd34E",
            jwks_path: "/eu-west-1_Ab12Cd34E/.well-known/jwks.json",
            audience: "5h3k1j9g7f5d3s1a0p8o6i4u2y",
            username_claim: "cognito:username",
            groups_claim: "cognito:groups",
            group_sent: GROUP,
            group_here: GROUP,
            account: "dana",
            signs_in_as: "dana",
            claims: |p, groups| {
                let (iat, exp) = times();
                json!({ "iss": p.issuer, "aud": p.audience, "sub": "3c1d7a52-0b9e-4f6a-8d2c-5e4f3a2b1c0d",
                    "token_use": "id", "auth_time": iat, "iat": iat, "exp": exp, "event_id": "a1b2", "email_verified": true,
                    "email": "dana@harbor.example.test", "cognito:username": p.account, "cognito:groups": groups })
            },
        },
        // PingOne: the subject is the user's id unless a name is mapped.
        Provider {
            name: "PingOne",
            issuer: "https://auth.pingone.test/0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d/as",
            jwks_path: "/0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d/as/jwks",
            audience: "https://cubes.example.test",
            username_claim: "preferred_username",
            groups_claim: "groups",
            group_sent: GROUP,
            group_here: GROUP,
            account: "dana",
            signs_in_as: "dana",
            claims: |p, groups| {
                let (iat, exp) = times();
                json!({ "iss": p.issuer, "aud": [p.audience], "client_id": "c0ffee00-1234-4abc-9def-000011112222",
                    "sub": "7d6c5b4a-3928-4170-8f6e-5d4c3b2a1908", "sid": "s-1", "env": "0a1b2c3d", "org": "9f8e7d6c",
                    "scope": "openid", "iat": iat, "exp": exp, "preferred_username": p.account, "groups": groups })
            },
        },
        // OneLogin.
        Provider {
            name: "OneLogin",
            issuer: "https://harbor.onelogin.test/oidc/2",
            jwks_path: "/oidc/2/certs",
            audience: "0f1e2d3c-4b5a-4968-8776-5a4b3c2d1e0f",
            username_claim: "preferred_username",
            groups_claim: "groups",
            group_sent: GROUP,
            group_here: GROUP,
            account: "dana",
            signs_in_as: "dana",
            claims: |p, groups| {
                let (iat, exp) = times();
                json!({ "iss": p.issuer, "aud": p.audience, "sub": "183920474", "iat": iat, "exp": exp, "sid": "f1",
                    "preferred_username": p.account, "email": "dana@harbor.example.test", "name": "Dana Wharf",
                    "updated_at": iat, "groups": groups })
            },
        },
        // Active Directory Federation Services: an issuer without TLS in
        // its name, the name in `upn`, and one group as text, not a list.
        Provider {
            name: "AD FS",
            issuer: "http://fs.harbor.example.test/adfs/services/trust",
            jwks_path: "/adfs/discovery/keys",
            audience: "urn:cubes:api",
            username_claim: "upn",
            groups_claim: "group",
            group_sent: GROUP,
            group_here: GROUP,
            account: "dana@harbor.example.test",
            signs_in_as: "dana@harbor.example.test",
            claims: |p, groups| {
                let (iat, exp) = times();
                let group = match groups {
                    [] => Value::Null,
                    [one] => json!(one),
                    several => json!(several),
                };
                let mut c = json!({ "iss": p.issuer, "aud": p.audience, "iat": iat, "nbf": iat, "exp": exp,
                    "apptype": "Confidential", "appid": "1c2d3e4f", "authmethod": "urn:oasis:names:tc:SAML:2.0:ac:classes:PasswordProtectedTransport",
                    "auth_time": "2026-01-05T09:00:00.000Z", "ver": "1.0", "scp": "openid", "sub": "Xk2", "upn": p.account });
                if !group.is_null() {
                    c["group"] = group;
                }
                c
            },
        },
    ]
}

fn oauth_for(p: &Provider, jwks_url: String) -> OAuthConfig {
    OAuthConfig {
        issuer: p.issuer.into(),
        audience: p.audience.into(),
        jwks_url: Some(jwks_url),
        username_claim: p.username_claim.into(),
        groups_claim: p.groups_claim.into(),
        ..Default::default()
    }
}

/// A token of each provider signs its user in under the name the provider
/// gives, with the provider's group where it gives one; and one that is
/// another issuer's, for another audience, past its time or signed by
/// someone else does not.
#[test]
fn tokens_of_common_identity_providers_sign_in() {
    let authority = Authority::start();
    let key = rsa("sig-2026-01", true);
    let stranger = rsa("sig-2026-01", false);
    for p in providers() {
        let jwks_url = authority.publish_provider(p.issuer, p.jwks_path, std::slice::from_ref(&key.jwk));
        let site = Site::start(SecurityMode::Mixed, oauth_for(&p, jwks_url), &[p.group_here]);
        let sign = |claims: &Value| token(Algorithm::RS256, &key, claims);

        // A member of the group.
        let sent: Vec<&str> =
            if p.group_sent.is_empty() { vec![] } else { vec![p.group_sent, "another the database has not"] };
        let member = sign(&(p.claims)(&p, &sent));
        assert_eq!(site.who(&member), (200, json!(p.signs_in_as)), "{}", p.name);
        assert_eq!(site.reads_the_dimension(&member), !p.group_sent.is_empty(), "{}: the group's right", p.name);
        let made = site.as_admin("GET", &format!("Users('{}')", p.signs_in_as), Value::Null);
        assert_eq!(made.status, 200, "{}: the user is made at the first sign-in: {}", p.name, made.text);
        // The same user without the group.
        let alone = sign(&(p.claims)(&p, &[]));
        assert_eq!(site.who(&alone).0, 200, "{}", p.name);
        assert!(!site.reads_the_dimension(&alone), "{}: no group, no right", p.name);

        // Not this provider's, not for here, past its time, or another's key.
        let altered = |change: &dyn Fn(&mut Value)| {
            let mut claims = (p.claims)(&p, &sent);
            change(&mut claims);
            claims
        };
        let elsewhere = altered(&|c| c["iss"] = json!(format!("{}x", p.issuer)));
        assert_eq!(site.who(&sign(&elsewhere)).0, 401, "{}: another issuer", p.name);
        // (Told apart to the letter: with or without the slash at its end.)
        let slash = altered(&|c| {
            c["iss"] = json!(match p.issuer.strip_suffix('/') {
                Some(without) => without.to_string(),
                None => format!("{}/", p.issuer),
            })
        });
        assert_eq!(site.who(&sign(&slash)).0, 401, "{}: the issuer but for a slash", p.name);
        let for_another = altered(&|c| c["aud"] = json!("https://another.example.test"));
        assert_eq!(site.who(&sign(&for_another)).0, 401, "{}: another audience", p.name);
        let late = altered(&|c| c["exp"] = json!(now() - 600));
        assert_eq!(site.who(&sign(&late)).0, 401, "{}: past its time", p.name);
        let forged = token(Algorithm::RS256, &stranger, &(p.claims)(&p, &sent));
        assert_eq!(site.who(&forged).0, 401, "{}: another's key under the same name", p.name);
        // The keys were fetched from where the provider publishes them,
        // and not again for every token.
        let fetched = authority.asked(p.jwks_path);
        assert!((1..=2).contains(&fetched), "{}: the key set was fetched {fetched} times", p.name);
    }
}

/// Microsoft Entra ID: a user in more groups than a token holds gets none
/// in it (a pointer to where they can be asked for instead), and signs in
/// without any; application roles can stand for groups; a token of another
/// tenant is another issuer's.
#[test]
fn entra_id_tokens_without_groups_and_with_roles() {
    let authority = Authority::start();
    let key = rsa("nOo3ZDrODXEK1jKWhXslHR_KXEg", true);
    let all = providers();
    let p = all.iter().find(|p| p.name == "Microsoft Entra ID (v2.0)").unwrap();
    let jwks_url = authority.publish_provider(p.issuer, p.jwks_path, std::slice::from_ref(&key.jwk));
    let mut oauth = oauth_for(p, jwks_url);
    let site = Site::start(SecurityMode::Mixed, oauth.clone(), &[ENTRA_GROUP, "Cubes.Reader"]);

    // Too many groups for the token: none in it.
    let mut over = (p.claims)(p, &[]);
    over.as_object_mut().unwrap().remove("groups");
    over["_claim_names"] = json!({ "groups": "src1" });
    over["_claim_sources"] =
        json!({ "src1": { "endpoint": "https://graph.microsoft.test/v1.0/users/9a8b/getMemberObjects" } });
    let t = token(Algorithm::RS256, &key, &over);
    assert_eq!(site.who(&t), (200, json!(p.account)));
    assert!(!site.reads_the_dimension(&t));
    // Another tenant's token: the same provider, another issuer.
    let mut other = (p.claims)(p, &[ENTRA_GROUP]);
    other["iss"] = json!("https://login.microsoftonline.test/00000000-1111-4222-8333-444444444444/v2.0");
    other["tid"] = json!("00000000-1111-4222-8333-444444444444");
    assert_eq!(site.who(&token(Algorithm::RS256, &key, &other)).0, 401);
    drop(site);

    // Application roles, where the database is told to read those.
    oauth.groups_claim = "roles".into();
    let site = Site::start(SecurityMode::Mixed, oauth, &[ENTRA_GROUP, "Cubes.Reader"]);
    let mut with_roles = (p.claims)(p, &[]);
    with_roles["roles"] = json!(["Cubes.Reader"]);
    assert!(site.reads_the_dimension(&token(Algorithm::RS256, &key, &with_roles)));
    // (A group id in `groups` is not looked at then.)
    assert!(!site.reads_the_dimension(&token(Algorithm::RS256, &key, &(p.claims)(p, &[ENTRA_GROUP]))));
}

/// Keycloak: realm roles lie inside a claim, named by a path; a group is a
/// path of its own, taken by its name.
#[test]
fn keycloak_roles_inside_a_claim_and_groups_as_paths() {
    let authority = Authority::start();
    let key = rsa("Xq7", true);
    let all = providers();
    let p = all.iter().find(|p| p.name == "Keycloak").unwrap();
    let jwks_url = authority.publish_provider(p.issuer, p.jwks_path, std::slice::from_ref(&key.jwk));
    let mut oauth = oauth_for(p, jwks_url);
    oauth.groups_claim = "realm_access.roles".into();
    let site = Site::start(SecurityMode::Mixed, oauth, &[GROUP]);
    let mut claims = (p.claims)(p, &[]);
    assert!(
        !site.reads_the_dimension(&token(Algorithm::RS256, &key, &claims)),
        "the realm's own roles are no groups here"
    );
    claims["realm_access"]["roles"] = json!(["offline_access", GROUP]);
    assert!(site.reads_the_dimension(&token(Algorithm::RS256, &key, &claims)));
    // A client's roles, one level further in.
    let mut oauth = oauth_for(p, format!("{}{}", authority.url, p.jwks_path));
    oauth.groups_claim = "resource_access.cubes.roles".into();
    let site = Site::start(SecurityMode::Mixed, oauth, &[GROUP]);
    let mut claims = (p.claims)(p, &[]);
    assert!(!site.reads_the_dimension(&token(Algorithm::RS256, &key, &claims)), "no such claim: no groups");
    claims["resource_access"]["cubes"] = json!({ "roles": [GROUP] });
    assert!(site.reads_the_dimension(&token(Algorithm::RS256, &key, &claims)));
    // (A path that leads to something that is no list of names: no groups,
    // and the sign-in stands.)
    claims["resource_access"]["cubes"] = json!({ "roles": { "not": "a list" } });
    let t = token(Algorithm::RS256, &key, &claims);
    assert_eq!(site.who(&t).0, 200);
    assert!(!site.reads_the_dimension(&t));
}

/// Amazon Cognito: an access token names no audience, only the client it
/// was issued to; it is for here when that client is the audience
/// configured, and for nobody when it is another client or when the token
/// names an audience too.
#[test]
fn cognito_access_tokens_name_their_client() {
    let authority = Authority::start();
    let key = rsa("c0g", true);
    let all = providers();
    let p = all.iter().find(|p| p.name == "Amazon Cognito (ID token)").unwrap();
    let jwks_url = authority.publish_provider(p.issuer, p.jwks_path, std::slice::from_ref(&key.jwk));
    let mut oauth = oauth_for(p, jwks_url);
    oauth.username_claim = "username".into();
    let site = Site::start(SecurityMode::Mixed, oauth, &[GROUP]);
    let (iat, exp) = times();
    let access = |client: &str| {
        json!({ "iss": p.issuer, "sub": "3c1d7a52-0b9e-4f6a-8d2c-5e4f3a2b1c0d", "token_use": "access", "scope": "openid",
            "auth_time": iat, "iat": iat, "exp": exp, "jti": "j1", "client_id": client, "username": "dana",
            "cognito:groups": [GROUP] })
    };
    let t = token(Algorithm::RS256, &key, &access(p.audience));
    assert_eq!(site.who(&t), (200, json!("dana")));
    assert!(site.reads_the_dimension(&t));
    assert_eq!(site.who(&token(Algorithm::RS256, &key, &access("another-client"))).0, 401);
    // An audience that is another's is not made good by the client's name.
    let mut both = access(p.audience);
    both["aud"] = json!("another-audience");
    assert_eq!(site.who(&token(Algorithm::RS256, &key, &both)).0, 401);
    // Neither an audience nor a client: for nobody.
    let mut neither = access(p.audience);
    neither.as_object_mut().unwrap().remove("client_id");
    assert_eq!(site.who(&token(Algorithm::RS256, &key, &neither)).0, 401);
}

/// What names the user: the claim configured; the subject where the token
/// has no such claim; nobody where it has neither, or where the claim is
/// no text. Users are told apart by the whole name a provider gives.
#[test]
fn the_user_is_the_claim_configured_or_the_subject() {
    let authority = Authority::start();
    let key = rsa("u1", true);
    let all = providers();
    let p = all.iter().find(|p| p.name == "Auth0").unwrap();
    let jwks_url = authority.publish_provider(p.issuer, p.jwks_path, std::slice::from_ref(&key.jwk));
    let site = Site::start(SecurityMode::Mixed, oauth_for(p, jwks_url), &[GROUP]);
    let sign = |claims: &Value| token(Algorithm::RS256, &key, claims);
    let mut claims = (p.claims)(p, &[]);
    assert_eq!(site.who(&sign(&claims)).1, json!(p.account));
    // Without the claim, the subject as the provider writes it.
    claims.as_object_mut().unwrap().remove(p.username_claim);
    assert_eq!(site.who(&sign(&claims)), (200, json!("auth0|65f0c2a9d1e84b0071a3c5e2")));
    // Signed in through another connection of the provider: another user.
    claims["sub"] = json!("google-oauth2|110169484474386276334");
    assert_eq!(site.who(&sign(&claims)), (200, json!("google-oauth2|110169484474386276334")));
    claims.as_object_mut().unwrap().remove("sub");
    assert_eq!(site.who(&sign(&claims)).0, 401, "nobody is named");
    claims[p.username_claim] = json!(["dana", "erin"]);
    assert_eq!(site.who(&sign(&claims)).0, 401, "a list of names is no name");
    claims[p.username_claim] = json!("");
    assert_eq!(site.who(&sign(&claims)).0, 401, "an empty name is no name");
}

/// The signature algorithms providers use: RSA with either padding and
/// with the longer hashes, the elliptic curve, the Edwards curve, each
/// where the configuration lists it and not where it does not; and never a
/// token that says it is not signed, or one "signed" with a published key
/// as if it were a shared secret.
#[test]
fn signature_algorithms() {
    let authority = Authority::start();
    let (r, e, d) = (rsa("r1", true), ec("e1"), ed("d1"));
    let issuer = "https://sso.example.test/realms/harbor";
    let jwks = "/realms/harbor/protocol/openid-connect/certs";
    let jwks_url = authority.publish_provider(issuer, jwks, &[r.jwk.clone(), e.jwk.clone(), d.jwk.clone()]);
    let (iat, exp) = times();
    let claims = json!({ "iss": issuer, "aud": "cubes", "iat": iat, "exp": exp, "sub": "dana" });
    let oauth = |algorithms: &[&str]| OAuthConfig {
        issuer: issuer.into(),
        audience: "cubes".into(),
        jwks_url: Some(jwks_url.clone()),
        algorithms: algorithms.iter().map(|a| a.to_string()).collect(),
        ..Default::default()
    };
    let every = [
        (Algorithm::RS256, &r),
        (Algorithm::RS384, &r),
        (Algorithm::RS512, &r),
        (Algorithm::PS256, &r),
        (Algorithm::PS384, &r),
        (Algorithm::PS512, &r),
        (Algorithm::ES256, &e),
        (Algorithm::EdDSA, &d),
    ];
    let names: Vec<String> = every.iter().map(|(a, _)| format!("{a:?}")).collect();
    let listed: Vec<&str> = names.iter().map(String::as_str).collect();
    let site = Site::start(SecurityMode::Mixed, oauth(&listed), &[]);
    for (alg, key) in &every {
        assert_eq!(site.who(&token(*alg, key, &claims)), (200, json!("dana")), "{alg:?}");
    }
    // A key of another kind than the algorithm is no key for it.
    saltydb_server::jwt::install();
    let mut header = jsonwebtoken::Header::new(Algorithm::RS256);
    header.kid = Some("e1".into());
    let crossed = format!("Bearer {}", jsonwebtoken::encode(&header, &claims, &r.signing).unwrap());
    assert_eq!(site.who(&crossed).0, 401);

    // As configured without saying: RS256 and ES256, no others.
    let site = Site::start(
        SecurityMode::Mixed,
        OAuthConfig { algorithms: OAuthConfig::default().algorithms, ..oauth(&[]) },
        &[],
    );
    for (alg, key) in &every {
        let taken = matches!(alg, Algorithm::RS256 | Algorithm::ES256);
        assert_eq!(site.who(&token(*alg, key, &claims)).0, if taken { 200 } else { 401 }, "{alg:?}");
    }
    // "Not signed", whatever the list says.
    let unsigned = format!(
        "Bearer {}.{}.",
        b64(json!({ "alg": "none", "typ": "JWT", "kid": "r1" }).to_string().as_bytes()),
        b64(claims.to_string().as_bytes())
    );
    assert_eq!(site.who(&unsigned).0, 401);
    let with_all = Site::start(SecurityMode::Mixed, oauth(&["RS256", "HS256", "none"]), &[]);
    assert_eq!(with_all.who(&unsigned).0, 401);
    // The published key used as a shared secret.
    let public = r.jwk["n"].as_str().unwrap();
    saltydb_server::jwt::install();
    let mut header = jsonwebtoken::Header::new(Algorithm::HS256);
    header.kid = Some("r1".into());
    let confused = format!(
        "Bearer {}",
        jsonwebtoken::encode(&header, &claims, &EncodingKey::from_secret(public.as_bytes()).unwrap()).unwrap()
    );
    assert_eq!(with_all.who(&confused).0, 401);
    assert_eq!(with_all.who(&token(Algorithm::RS256, &r, &claims)).0, 200);
}

/// The key set over HTTP: fetched once for many tokens; read again when a
/// token names a key it has not (keys rotate), but not for every such
/// token; and what was fetched goes on being used while the authority does
/// not answer. A set as providers publish it, with keys for other uses and
/// certificates beside the keys, is read for its signing keys.
#[test]
fn keys_are_fetched_from_the_authority_and_kept() {
    let authority = Authority::start();
    let (first, second) = (rsa("2026-01", true), ec("2026-02"));
    let issuer = "https://dev-204177.okta.test/oauth2/default";
    let jwks = "/oauth2/default/v1/keys";
    // (As published: a key for encryption beside the signing key, and the
    // certificate fields some providers add.)
    let mut as_published = first.jwk.clone();
    as_published["alg"] = json!("RS256");
    as_published["x5t"] = json!("nOo3ZDrODXEK1jKWhXslHR_KXEg");
    as_published["x5c"] = json!(["MIIDBTCCAe2gAwIBAgIQ"]);
    let mut for_encryption = first.jwk.clone();
    for_encryption["kid"] = json!("enc-1");
    for_encryption["use"] = json!("enc");
    for_encryption["alg"] = json!("RSA-OAEP");
    let jwks_url = authority.publish_provider(issuer, jwks, &[for_encryption.clone(), as_published.clone()]);
    let site = Site::start(
        SecurityMode::Mixed,
        OAuthConfig {
            issuer: issuer.into(),
            audience: "api://default".into(),
            jwks_url: Some(jwks_url),
            username_claim: "sub".into(),
            ..Default::default()
        },
        &[],
    );
    let (iat, exp) = times();
    let claims = |user: &str| json!({ "iss": issuer, "aud": "api://default", "iat": iat, "exp": exp, "sub": user });
    for user in ["dana", "erin", "finn", "dana", "erin"] {
        assert_eq!(site.who(&token(Algorithm::RS256, &first, &claims(user))).0, 200);
    }
    assert_eq!(authority.asked(jwks), 1, "one fetch for five tokens of three users");

    // The authority signs with a new key: read again, once.
    authority.publish(jwks, &json!({ "keys": [for_encryption, as_published, second.jwk] }));
    assert_eq!(site.who(&token(Algorithm::ES256, &second, &claims("dana"))).0, 200);
    assert_eq!(authority.asked(jwks), 2);
    // (The old key is still published, as during a rotation: still taken.)
    assert_eq!(site.who(&token(Algorithm::RS256, &first, &claims("dana"))).0, 200);
    // Tokens naming keys nobody publishes do not have the set fetched each time.
    let unknown = Key { kid: "never-published".into(), ..rsa("x", false) };
    for _ in 0..5 {
        assert_eq!(site.who(&token(Algorithm::RS256, &unknown, &claims("dana"))).0, 401);
    }
    assert_eq!(authority.asked(jwks), 2, "fetched a moment ago: not again");

    // The authority stops answering: the keys it gave go on being used.
    authority.withdraw(jwks);
    assert_eq!(site.who(&token(Algorithm::RS256, &first, &claims("finn"))).0, 200);
    assert_eq!(site.who(&token(Algorithm::ES256, &second, &claims("finn"))).0, 200);
}

/// A database whose authority has never answered takes no token, and takes
/// them once it does.
#[test]
fn an_authority_that_is_not_there_yet() {
    let authority = Authority::start();
    let key = rsa("k", true);
    let issuer = "https://harbor.onelogin.test/oidc/2";
    let site = Site::start(
        SecurityMode::Mixed,
        OAuthConfig {
            issuer: issuer.into(),
            audience: "cubes".into(),
            jwks_url: Some(format!("{}/oidc/2/certs", authority.url)),
            jwks_file: None,
            ..Default::default()
        },
        &[],
    );
    let (iat, exp) = times();
    let t =
        token(Algorithm::RS256, &key, &json!({ "iss": issuer, "aud": "cubes", "iat": iat, "exp": exp, "sub": "dana" }));
    assert_eq!(site.who(&t).0, 401, "no keys published");
    // (Passwords are taken all the while.)
    assert_eq!(site.who(&site.admin).0, 200);
    // (Not that the answer is a key set: no token either.)
    authority.publish("/oidc/2/certs", &json!({ "error": "temporarily_unavailable" }));
    assert_eq!(site.who(&t).0, 401);
}

/// The times a token names: not before its time, not after it, and never
/// one that names no end.
#[test]
fn a_token_is_taken_between_its_times() {
    let authority = Authority::start();
    let key = rsa("t", true);
    let issuer = "https://auth.pingone.test/0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d/as";
    let jwks_url = authority.publish_provider(
        issuer,
        "/0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d/as/jwks",
        std::slice::from_ref(&key.jwk),
    );
    let site = Site::start(
        SecurityMode::Mixed,
        OAuthConfig { issuer: issuer.into(), audience: "cubes".into(), jwks_url: Some(jwks_url), ..Default::default() },
        &[],
    );
    let base = json!({ "iss": issuer, "aud": "cubes", "sub": "dana" });
    let with = |times: Value| {
        let mut c = base.clone();
        for (k, v) in times.as_object().unwrap() {
            c[k] = v.clone();
        }
        site.who(&token(Algorithm::RS256, &key, &c)).0
    };
    let t = now();
    assert_eq!(with(json!({ "iat": t, "nbf": t - 5, "exp": t + 300 })), 200);
    assert_eq!(with(json!({ "iat": t, "exp": t + 300 })), 200, "no start named: from the first");
    assert_eq!(with(json!({ "iat": t, "nbf": t + 3600, "exp": t + 7200 })), 401, "not yet");
    assert_eq!(with(json!({ "iat": t - 7200, "nbf": t - 7200, "exp": t - 3600 })), 401, "no longer");
    assert_eq!(with(json!({ "iat": t, "nbf": t - 5 })), 401, "no end named");
    // (Clocks differ by seconds between machines: a token a few seconds
    // ahead of this one's is taken.)
    assert_eq!(with(json!({ "iat": t + 5, "nbf": t + 5, "exp": t + 300 })), 200);
}

/// A database that takes tokens only: a password is not a sign-in, the
/// challenge says what is, and the first administrator comes from the
/// provider's groups where the configuration lets them administer.
#[test]
fn a_database_that_takes_tokens_only() {
    let authority = Authority::start();
    let key = rsa("o", true);
    let all = providers();
    let p = all.iter().find(|p| p.name == "Okta").unwrap();
    let jwks_url = authority.publish_provider(p.issuer, p.jwks_path, std::slice::from_ref(&key.jwk));
    let mut oauth = oauth_for(p, jwks_url);
    let site = Site::start(SecurityMode::OAuth, oauth.clone(), &[]);
    let refused = send(&site.base, &site.admin, "GET", "ActiveUser", Value::Null);
    assert_eq!((refused.status, refused.challenge.as_deref()), (401, Some("Bearer")));
    let nothing = http::get(&format!("{}/ActiveUser", site.base)).call();
    assert!(matches!(nothing, Err(ureq::Error::StatusCode(401))), "no credentials at all");
    // The provider's word does not make an administrator unless the
    // configuration says it may.
    let boss = token(Algorithm::RS256, &key, &(p.claims)(p, &["ADMIN"]));
    assert_eq!(site.who(&boss), (200, json!(p.account)));
    assert!(send(&site.base, &boss, "POST", "Groups", json!({ "Name": GROUP })).status >= 400);
    drop(site);

    oauth.administrator_groups_from_token = true;
    let site = Site::start(SecurityMode::OAuth, oauth, &[]);
    let made = send(&site.base, &boss, "POST", "Groups", json!({ "Name": GROUP }));
    assert_eq!(made.status, 201, "{}", made.text);
    let member = token(Algorithm::RS256, &key, &(p.claims)(p, &[GROUP]));
    assert!(send(&site.base, &member, "POST", "Groups", json!({ "Name": "more" })).status >= 400);
    // The token as a scheme in any case of letters; nothing else after it.
    let lower = boss.replacen("Bearer ", "bearer ", 1);
    assert_eq!(site.who(&lower).0, 200);
    assert_eq!(site.who("Bearer").0, 401);
    assert_eq!(site.who(&format!("{boss} and more")).0, 401);
}
