//! Where mail programs look for the key of an address by themselves (Web Key Directory,
//! draft-koch-openpgp-webkey-service, section 3.1).

use pgp::crypto::hash::HashAlgorithm;

use super::{address, Broken, Cert};

/// The files of the folder `.well-known/openpgpkey`, for either host a program may ask.
pub fn directory(account: &str, cert: &Cert) -> Result<Vec<(String, Vec<u8>)>, Broken> {
    address(account)?;
    let (local, domain) = account.rsplit_once('@').ok_or(Broken::Address)?;
    let (name, key) = (name(local)?, cert.bytes()?);
    Ok(["", domain].iter().flat_map(|host| {
        let at = |file: String| if host.is_empty() { file } else { format!("{host}/{file}") };
        [(at("policy".into()), Vec::new()), (at(format!("hu/{name}")), key.clone())]
    }).collect())
}

/// SHA-1 of the lower case local part in z-base-32. A name to find a file by, no protection of anything.
fn name(local: &str) -> Result<String, Broken> {
    let digest = HashAlgorithm::Sha1.digest(local.to_ascii_lowercase().as_bytes()).map_err(|_| Broken::Address)?;
    let of = |bits: &[u8]| {
        let n = bits.iter().fold(0u64, |n, b| n << 8 | u64::from(*b));
        (0..8).rev().map(move |i| char::from(b"ybndrfg8ejkmcpqxot1uwisza345h769"[(n >> (5 * i)) as usize & 31]))
    };
    Ok(digest.chunks_exact(5).flat_map(of).collect())
}

/// The example of the draft.
#[test]
fn a_local_part_is_named_as_the_draft_does() {
    assert_eq!(name("Joe.Doe").as_deref(), Ok("iy9q119eutrkn8s1mk4r39qejnbu3n5q"));
}
