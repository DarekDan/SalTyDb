//! The cryptography of JSON Web Tokens (the session tokens the server signs,
//! the bearer tokens of an identity provider it checks): ring, as for TLS.
//! The token library leaves its cryptography to a provider of the program's
//! choosing; its own are built on other libraries (a C library built with
//! CMake, or a second pure-Rust stack), so the server brings its own over
//! the ring already in the build. [`install`] makes it the process's provider;
//! anything that signs or checks a token calls it first.

use jsonwebtoken::crypto::{CryptoProvider, JwtSigner, JwtVerifier, KeyUtils};
use jsonwebtoken::errors::{Error, ErrorKind, Result};
use jsonwebtoken::jwk::{EllipticCurve, ThumbprintHash};
use jsonwebtoken::signature::{self, Signer, Verifier};
use jsonwebtoken::{Algorithm, AlgorithmFamily, DecodingKey, DecodingKeyKind, EncodingKey};
use ring::rand::SystemRandom;
use ring::signature::{self as sig, KeyPair};
use ring::{digest, hmac};

/// The provider: every algorithm of the token library (HMAC, RSA PKCS#1 and
/// PSS, ECDSA P-256 and P-384, Ed25519).
pub static PROVIDER: CryptoProvider = CryptoProvider {
    signer_factory: new_signer,
    verifier_factory: new_verifier,
    key_utils: KeyUtils {
        rsa_pub_components_from_private_key,
        rsa_pub_components_from_public_key,
        ec_pub_components_from_private_key,
        ed_pub_components_from_private_key,
        compute_digest,
    },
};

/// Makes [`PROVIDER`] the process's token cryptography (once; later calls
/// do nothing).
pub fn install() {
    // (Err: installed already, by an earlier call.)
    let _ = PROVIDER.install_default();
}

fn hmac_algorithm(alg: Algorithm) -> Option<hmac::Algorithm> {
    match alg {
        Algorithm::HS256 => Some(hmac::HMAC_SHA256),
        Algorithm::HS384 => Some(hmac::HMAC_SHA384),
        Algorithm::HS512 => Some(hmac::HMAC_SHA512),
        _ => None,
    }
}

fn rsa_signing(alg: Algorithm) -> Option<&'static dyn sig::RsaEncoding> {
    match alg {
        Algorithm::RS256 => Some(&sig::RSA_PKCS1_SHA256),
        Algorithm::RS384 => Some(&sig::RSA_PKCS1_SHA384),
        Algorithm::RS512 => Some(&sig::RSA_PKCS1_SHA512),
        Algorithm::PS256 => Some(&sig::RSA_PSS_SHA256),
        Algorithm::PS384 => Some(&sig::RSA_PSS_SHA384),
        Algorithm::PS512 => Some(&sig::RSA_PSS_SHA512),
        _ => None,
    }
}

fn rsa_verification(alg: Algorithm) -> Option<&'static sig::RsaParameters> {
    match alg {
        Algorithm::RS256 => Some(&sig::RSA_PKCS1_2048_8192_SHA256),
        Algorithm::RS384 => Some(&sig::RSA_PKCS1_2048_8192_SHA384),
        Algorithm::RS512 => Some(&sig::RSA_PKCS1_2048_8192_SHA512),
        Algorithm::PS256 => Some(&sig::RSA_PSS_2048_8192_SHA256),
        Algorithm::PS384 => Some(&sig::RSA_PSS_2048_8192_SHA384),
        Algorithm::PS512 => Some(&sig::RSA_PSS_2048_8192_SHA512),
        _ => None,
    }
}

fn ecdsa_signing(alg: Algorithm) -> Option<&'static sig::EcdsaSigningAlgorithm> {
    match alg {
        Algorithm::ES256 => Some(&sig::ECDSA_P256_SHA256_FIXED_SIGNING),
        Algorithm::ES384 => Some(&sig::ECDSA_P384_SHA384_FIXED_SIGNING),
        _ => None,
    }
}

fn ecdsa_verification(alg: Algorithm) -> Option<&'static sig::EcdsaVerificationAlgorithm> {
    match alg {
        Algorithm::ES256 => Some(&sig::ECDSA_P256_SHA256_FIXED),
        Algorithm::ES384 => Some(&sig::ECDSA_P384_SHA384_FIXED),
        _ => None,
    }
}

/// A key of the algorithm's family, or none at all: an HMAC algorithm with
/// a public key (or the reverse) is refused, never tried.
fn of_family(alg: Algorithm, family: AlgorithmFamily) -> Result<()> {
    if alg.family() == family {
        Ok(())
    } else {
        Err(ErrorKind::InvalidKeyFormat.into())
    }
}

enum SigningKey {
    Hmac(hmac::Key),
    Rsa(sig::RsaKeyPair, &'static dyn sig::RsaEncoding),
    Ecdsa(sig::EcdsaKeyPair),
    Ed25519(sig::Ed25519KeyPair),
}

struct RingSigner {
    alg: Algorithm,
    key: SigningKey,
}

impl Signer<Vec<u8>> for RingSigner {
    fn try_sign(&self, msg: &[u8]) -> std::result::Result<Vec<u8>, signature::Error> {
        match &self.key {
            SigningKey::Hmac(key) => Ok(hmac::sign(key, msg).as_ref().to_vec()),
            SigningKey::Rsa(pair, padding) => {
                let mut out = vec![0; pair.public().modulus_len()];
                pair.sign(*padding, &SystemRandom::new(), msg, &mut out).map_err(|_| signature::Error::new())?;
                Ok(out)
            }
            SigningKey::Ecdsa(pair) => {
                Ok(pair.sign(&SystemRandom::new(), msg).map_err(|_| signature::Error::new())?.as_ref().to_vec())
            }
            SigningKey::Ed25519(pair) => Ok(pair.sign(msg).as_ref().to_vec()),
        }
    }
}

impl JwtSigner for RingSigner {
    fn algorithm(&self) -> Algorithm {
        self.alg
    }
}

fn new_signer(alg: &Algorithm, key: &EncodingKey) -> Result<Box<dyn JwtSigner>> {
    let alg = *alg;
    of_family(alg, key.family())?;
    let bytes = key.as_bytes();
    let key = if let Some(h) = hmac_algorithm(alg) {
        SigningKey::Hmac(hmac::Key::new(h, bytes))
    } else if let Some(padding) = rsa_signing(alg) {
        let pair = sig::RsaKeyPair::from_der(bytes).map_err(|e| ErrorKind::InvalidRsaKey(e.to_string()))?;
        SigningKey::Rsa(pair, padding)
    } else if let Some(curve) = ecdsa_signing(alg) {
        let pair = sig::EcdsaKeyPair::from_pkcs8(curve, bytes, &SystemRandom::new())
            .map_err(|_| Error::from(ErrorKind::InvalidEcdsaKey))?;
        SigningKey::Ecdsa(pair)
    } else {
        let pair = sig::Ed25519KeyPair::from_pkcs8_maybe_unchecked(bytes)
            .map_err(|_| Error::from(ErrorKind::InvalidEddsaKey))?;
        SigningKey::Ed25519(pair)
    };
    Ok(Box::new(RingSigner { alg, key }))
}

enum VerifyingKey {
    Hmac(hmac::Key),
    /// A public key as bytes (DER for RSA, the uncompressed point for
    /// ECDSA, the 32 bytes of an Ed25519 key).
    Public(&'static dyn sig::VerificationAlgorithm, Vec<u8>),
    /// An RSA key as its modulus and exponent (as a key set gives it).
    RsaComponents(&'static sig::RsaParameters, Vec<u8>, Vec<u8>),
}

struct RingVerifier {
    alg: Algorithm,
    key: VerifyingKey,
}

impl Verifier<Vec<u8>> for RingVerifier {
    fn verify(&self, msg: &[u8], signature: &Vec<u8>) -> std::result::Result<(), signature::Error> {
        let checked = match &self.key {
            VerifyingKey::Hmac(key) => hmac::verify(key, msg, signature),
            VerifyingKey::Public(alg, public) => sig::UnparsedPublicKey::new(*alg, public).verify(msg, signature),
            VerifyingKey::RsaComponents(params, n, e) => {
                sig::RsaPublicKeyComponents { n, e }.verify(params, msg, signature)
            }
        };
        checked.map_err(|_| signature::Error::new())
    }
}

impl JwtVerifier for RingVerifier {
    fn algorithm(&self) -> Algorithm {
        self.alg
    }
}

fn new_verifier(alg: &Algorithm, key: &DecodingKey) -> Result<Box<dyn JwtVerifier>> {
    let alg = *alg;
    of_family(alg, key.family())?;
    let key = if let Some(h) = hmac_algorithm(alg) {
        VerifyingKey::Hmac(hmac::Key::new(h, key.try_get_as_bytes()?))
    } else if let Some(params) = rsa_verification(alg) {
        match key.kind() {
            DecodingKeyKind::SecretOrDer(der) => VerifyingKey::Public(params, der.clone()),
            DecodingKeyKind::RsaModulusExponent { n, e } => VerifyingKey::RsaComponents(params, n.clone(), e.clone()),
        }
    } else if let Some(curve) = ecdsa_verification(alg) {
        VerifyingKey::Public(curve, key.try_get_as_bytes()?.to_vec())
    } else {
        VerifyingKey::Public(&sig::ED25519, key.try_get_as_bytes()?.to_vec())
    };
    Ok(Box::new(RingVerifier { alg, key }))
}

fn rsa_pub_components_from_private_key(der: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let pair = sig::RsaKeyPair::from_der(der).map_err(|e| ErrorKind::InvalidRsaKey(e.to_string()))?;
    let public = sig::RsaPublicKeyComponents::<Vec<u8>>::from(pair.public());
    Ok((public.n, public.e))
}

/// The modulus and exponent of a PKCS#1 `RSAPublicKey` (a DER sequence of
/// two integers; ring reads such keys but does not hand out their parts).
fn rsa_pub_components_from_public_key(der: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    fn invalid() -> Error {
        ErrorKind::InvalidRsaKey("not a PKCS#1 RSA public key".into()).into()
    }
    /// One DER element of `tag`: its contents and what follows it.
    fn element(input: &[u8], tag: u8) -> Result<(&[u8], &[u8])> {
        let (&found, rest) = input.split_first().ok_or_else(invalid)?;
        let (&first, rest) = rest.split_first().ok_or_else(invalid)?;
        if found != tag {
            return Err(invalid());
        }
        let (len, rest) = if first < 0x80 {
            (usize::from(first), rest)
        } else {
            let octets = usize::from(first & 0x7f);
            if octets == 0 || octets > 4 || rest.len() < octets {
                return Err(invalid());
            }
            let len = rest[..octets].iter().fold(0usize, |n, b| (n << 8) | usize::from(*b));
            (len, &rest[octets..])
        };
        if rest.len() < len {
            return Err(invalid());
        }
        Ok(rest.split_at(len))
    }
    /// An unsigned integer without the zero octet DER puts before a high bit.
    fn unsigned(int: &[u8]) -> Vec<u8> {
        let skip = int.iter().take_while(|b| **b == 0).count().min(int.len().saturating_sub(1));
        int[skip..].to_vec()
    }
    let (sequence, trailing) = element(der, 0x30)?;
    let (n, rest) = element(sequence, 0x02)?;
    let (e, rest) = element(rest, 0x02)?;
    if !trailing.is_empty() || !rest.is_empty() || n.is_empty() || e.is_empty() {
        return Err(invalid());
    }
    Ok((unsigned(n), unsigned(e)))
}

fn ec_pub_components_from_private_key(pkcs8: &[u8], alg: Algorithm) -> Result<(EllipticCurve, Vec<u8>, Vec<u8>)> {
    let (signing, curve, half) = match alg {
        Algorithm::ES256 => (&sig::ECDSA_P256_SHA256_FIXED_SIGNING, EllipticCurve::P256, 32),
        Algorithm::ES384 => (&sig::ECDSA_P384_SHA384_FIXED_SIGNING, EllipticCurve::P384, 48),
        _ => return Err(ErrorKind::InvalidEcdsaKey.into()),
    };
    let pair = sig::EcdsaKeyPair::from_pkcs8(signing, pkcs8, &SystemRandom::new())
        .map_err(|_| Error::from(ErrorKind::InvalidEcdsaKey))?;
    let point = pair.public_key().as_ref();
    if point.len() != 1 + 2 * half || point[0] != 4 {
        return Err(ErrorKind::InvalidEcdsaKey.into());
    }
    let (x, y) = point[1..].split_at(half);
    Ok((curve, x.to_vec(), y.to_vec()))
}

fn ed_pub_components_from_private_key(pkcs8: &[u8], curve: &EllipticCurve) -> Result<Vec<u8>> {
    match curve {
        EllipticCurve::Ed25519 => Ok(sig::Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8)
            .map_err(|_| Error::from(ErrorKind::InvalidEddsaKey))?
            .public_key()
            .as_ref()
            .to_vec()),
        _ => Err(ErrorKind::InvalidAlgorithm.into()),
    }
}

fn compute_digest(data: &[u8], hash: ThumbprintHash) -> Result<Vec<u8>> {
    let alg = match hash {
        ThumbprintHash::SHA256 => &digest::SHA256,
        ThumbprintHash::SHA384 => &digest::SHA384,
        ThumbprintHash::SHA512 => &digest::SHA512,
        other => return Err(ErrorKind::Provider(format!("no digest {other:?}")).into()),
    };
    Ok(digest::digest(alg, data).as_ref().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use serde_json::{json, Value};

    const RSA_PEM: &[u8] = include_bytes!("../tests/data/sso/authority-rsa.pem");
    const RSA_JWK: &str = include_str!("../tests/data/sso/authority-rsa.jwk.json");
    const OTHER_RSA_PEM: &[u8] = include_bytes!("../tests/data/sso/stranger-rsa.pem");

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    fn validation(alg: Algorithm) -> jsonwebtoken::Validation {
        let mut v = jsonwebtoken::Validation::new(alg);
        v.required_spec_claims.clear();
        v.validate_exp = false;
        v
    }

    fn encode(alg: Algorithm, key: &EncodingKey) -> String {
        install();
        jsonwebtoken::encode(&jsonwebtoken::Header::new(alg), &json!({ "sub": "ada" }), key).unwrap()
    }

    fn decodes(token: &str, alg: Algorithm, key: &DecodingKey) -> bool {
        install();
        jsonwebtoken::decode::<Value>(token, key, &validation(alg)).is_ok_and(|d| d.claims["sub"] == "ada")
    }

    /// The token with one character of its signature changed.
    fn tampered(token: &str) -> String {
        let mut t = token.to_string();
        let last = t.pop().unwrap();
        t.push(if last == 'A' { 'B' } else { 'A' });
        t
    }

    /// Each pair: a signing key, the key that checks it, and one that does not.
    fn keys(alg: Algorithm) -> (EncodingKey, DecodingKey, DecodingKey) {
        let rng = SystemRandom::new();
        match alg.family() {
            AlgorithmFamily::Hmac => (
                EncodingKey::from_secret(b"the session key").unwrap(),
                DecodingKey::from_secret(b"the session key").unwrap(),
                DecodingKey::from_secret(b"another key").unwrap(),
            ),
            AlgorithmFamily::Rsa => {
                let jwk: jsonwebtoken::jwk::Jwk = serde_json::from_str(RSA_JWK).unwrap();
                let other = EncodingKey::from_rsa_pem(OTHER_RSA_PEM).unwrap();
                let other = sig::RsaKeyPair::from_der(other.as_bytes()).unwrap();
                (
                    EncodingKey::from_rsa_pem(RSA_PEM).unwrap(),
                    DecodingKey::from_jwk(&jwk).unwrap(),
                    DecodingKey::from_rsa_der(other.public().as_ref()),
                )
            }
            AlgorithmFamily::Ec => {
                let curve = ecdsa_signing(alg).unwrap();
                let point = |pkcs8: &[u8]| {
                    sig::EcdsaKeyPair::from_pkcs8(curve, pkcs8, &rng).unwrap().public_key().as_ref().to_vec()
                };
                let pkcs8 = sig::EcdsaKeyPair::generate_pkcs8(curve, &rng).unwrap();
                let other = sig::EcdsaKeyPair::generate_pkcs8(curve, &rng).unwrap();
                (
                    EncodingKey::from_ec_der(pkcs8.as_ref()),
                    DecodingKey::from_ec_der(&point(pkcs8.as_ref())),
                    DecodingKey::from_ec_der(&point(other.as_ref())),
                )
            }
            AlgorithmFamily::Ed => {
                let public =
                    |pkcs8: &[u8]| sig::Ed25519KeyPair::from_pkcs8(pkcs8).unwrap().public_key().as_ref().to_vec();
                let pkcs8 = sig::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
                let other = sig::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
                (
                    EncodingKey::from_ed_der(pkcs8.as_ref()),
                    DecodingKey::from_ed_components(&b64(&public(pkcs8.as_ref()))).unwrap(),
                    DecodingKey::from_ed_der(&public(other.as_ref())),
                )
            }
        }
    }

    const ALL: [Algorithm; 12] = [
        Algorithm::HS256,
        Algorithm::HS384,
        Algorithm::HS512,
        Algorithm::RS256,
        Algorithm::RS384,
        Algorithm::RS512,
        Algorithm::PS256,
        Algorithm::PS384,
        Algorithm::PS512,
        Algorithm::ES256,
        Algorithm::ES384,
        Algorithm::EdDSA,
    ];

    #[test]
    fn every_algorithm_signs_and_checks_and_refuses_what_it_did_not_sign() {
        for alg in ALL {
            let (signing, checking, other) = keys(alg);
            let token = encode(alg, &signing);
            assert!(decodes(&token, alg, &checking), "{alg:?}: its own token refused");
            assert!(!decodes(&tampered(&token), alg, &checking), "{alg:?}: a changed signature taken");
            assert!(!decodes(&token, alg, &other), "{alg:?}: taken with another key");
        }
    }

    #[test]
    fn a_key_of_another_family_is_refused() {
        // (An RSA public key used as an HMAC secret: the confusion of
        // algorithms a forged token tries.)
        let rsa = EncodingKey::from_rsa_pem(RSA_PEM).unwrap();
        let public_der = sig::RsaKeyPair::from_der(rsa.as_bytes()).unwrap().public().as_ref().to_vec();
        let rsa_public = DecodingKey::from_rsa_der(&public_der);
        let forged = encode(Algorithm::HS256, &EncodingKey::from_secret(&public_der).unwrap());
        assert!(!decodes(&forged, Algorithm::HS256, &rsa_public));
        assert!(new_verifier(&Algorithm::HS256, &rsa_public).is_err());
        // (And the other way: an HMAC secret is no RSA key.)
        let secret = EncodingKey::from_secret(rsa.as_bytes()).unwrap();
        assert!(new_signer(&Algorithm::RS256, &secret).is_err());
    }

    #[test]
    fn the_key_utilities_give_the_published_parts_of_a_key() {
        install();
        let rsa = EncodingKey::from_rsa_pem(RSA_PEM).unwrap();
        let jwk: Value = serde_json::from_str(RSA_JWK).unwrap();
        let (n, e) = rsa_pub_components_from_private_key(rsa.as_bytes()).unwrap();
        assert_eq!(
            (b64(&n), b64(&e)),
            (jwk["n"].as_str().unwrap().to_string(), jwk["e"].as_str().unwrap().to_string())
        );
        let public = sig::RsaKeyPair::from_der(rsa.as_bytes()).unwrap().public().as_ref().to_vec();
        assert_eq!(rsa_pub_components_from_public_key(&public).unwrap(), (n, e));
        assert!(rsa_pub_components_from_public_key(&public[..public.len() - 1]).is_err());
        assert!(rsa_pub_components_from_public_key(&[public.as_slice(), &[0]].concat()).is_err());

        let rng = SystemRandom::new();
        let pkcs8 = sig::EcdsaKeyPair::generate_pkcs8(&sig::ECDSA_P384_SHA384_FIXED_SIGNING, &rng).unwrap();
        let point = sig::EcdsaKeyPair::from_pkcs8(&sig::ECDSA_P384_SHA384_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap()
            .public_key()
            .as_ref()
            .to_vec();
        let (curve, x, y) = ec_pub_components_from_private_key(pkcs8.as_ref(), Algorithm::ES384).unwrap();
        assert_eq!((curve, [x, y].concat()), (EllipticCurve::P384, point[1..].to_vec()));

        assert_eq!(
            b64(&compute_digest(b"abc", ThumbprintHash::SHA256).unwrap()),
            "ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa0"
        );
        // (The thumbprint of a key set's RSA key, through the provider.)
        let jwk: jsonwebtoken::jwk::Jwk = serde_json::from_str(RSA_JWK).unwrap();
        assert_eq!(jwk.thumbprint(ThumbprintHash::SHA256).unwrap().len(), 43);
    }

    #[test]
    fn the_published_key_of_a_signing_key_checks_its_tokens() {
        // (The key set entry the library makes of a signing key, through the
        // key utilities: RSA and both ECDSA curves. The library makes an
        // Ed25519 entry only of a key without its public half, which ring
        // does not write, so that one is checked on its own below.)
        install();
        for alg in ALL.into_iter().filter(|a| matches!(a.family(), AlgorithmFamily::Rsa | AlgorithmFamily::Ec)) {
            let (signing, _, _) = keys(alg);
            let jwk = jsonwebtoken::jwk::Jwk::from_encoding_key(&signing, alg).unwrap();
            let published = DecodingKey::from_jwk(&jwk).unwrap();
            assert!(decodes(&encode(alg, &signing), alg, &published), "{alg:?}: its published key refused its token");
        }
        let pkcs8 = sig::Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let public = sig::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap().public_key().as_ref().to_vec();
        assert_eq!(ed_pub_components_from_private_key(pkcs8.as_ref(), &EllipticCurve::Ed25519).unwrap(), public);
        assert!(ed_pub_components_from_private_key(pkcs8.as_ref(), &EllipticCurve::P256).is_err());
    }
}
