//! The signed token of an incoming call. It does not cover the body.

use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::Deserialize;

const ISSUER: &str = "https://api.botframework.com";
/// Seconds a clock may be off.
const LEEWAY: u64 = 300;

/// Text only: the library alone would also take a list that holds the right name among others.
#[derive(Deserialize)]
struct Claims {
    iss: String,
    aud: String,
    /// Microsoft writes the name both ways.
    #[serde(alias = "serviceUrl")]
    serviceurl: String,
}

/// The id of the key it names, if it is signed the one way Microsoft does. Nothing of it is proven yet.
pub fn key_id(token: &str) -> Option<String> {
    let head = decode_header(token).ok()?;
    if head.alg != Algorithm::RS256 { return None; }
    head.kid.filter(|id| (1..=128).contains(&id.len()))
}

/// The address the caller vouches for, by the system's clock.
pub fn vouched(token: &str, key: &DecodingKey, app: &str) -> Option<String> {
    let mut v = Validation::new(Algorithm::RS256);
    v.set_required_spec_claims(&["exp", "nbf", "iss", "aud"]);
    v.set_issuer(&[ISSUER]);
    v.set_audience(&[app]);
    v.validate_nbf = true;
    v.leeway = LEEWAY;
    let c = decode::<Claims>(token, key, &v).ok()?.claims;
    (c.iss == ISSUER && c.aud == app).then_some(c.serviceurl)
}
