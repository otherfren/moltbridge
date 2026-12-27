//! Whether a person belongs to the organisation, by the member details of their chat with the bot.

use serde::Deserialize;

use super::Own;
use crate::store::Private;

pub enum Member {
    /// Their name and the address people know them by.
    Own { name: Private, username: Private },
    /// A guest, or somebody who cannot be recognised.
    Stranger,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Details {
    id: Option<String>,
    /// Microsoft's pages show both names for it.
    object_id: Option<String>,
    aad_object_id: Option<String>,
    tenant_id: Option<String>,
    user_principal_name: Option<String>,
    email: Option<String>,
    name: Option<String>,
}

/// `None`: not member details at all, which is a failed call. `person` is the object id of the call's sender.
pub fn member(reply: &[u8], person: &str, own: &Own) -> Option<Member> {
    let mut all: Vec<Details> = serde_json::from_slice(reply).ok()?;
    let bot = |id: &str| id.strip_prefix("28:").is_some_and(|app| app.eq_ignore_ascii_case(&own.app));
    all.retain(|d| !d.id.as_deref().is_some_and(bot));
    // in a chat of several, others would read the replies
    if all.len() != 1 { return Some(Member::Stranger); }
    let is = |id: &Option<String>| id.as_ref().is_none_or(|id| id.eq_ignore_ascii_case(person));
    let found = all.into_iter().find(|d| (d.object_id.is_some() || d.aad_object_id.is_some()) && is(&d.object_id) && is(&d.aad_object_id));
    let Some(d) = found else { return Some(Member::Stranger) };
    let sign_in = d.user_principal_name.filter(|n| !n.trim().is_empty() && !n.to_ascii_uppercase().contains("#EXT#"));
    let home = d.tenant_id.is_none_or(|t| t.eq_ignore_ascii_case(&own.tenant));
    let (Some(sign_in), true) = (sign_in, home) else { return Some(Member::Stranger) };
    let fits = |s: &String| (1..=320).contains(&s.len());
    let Some(username) = d.email.filter(fits).or(Some(sign_in).filter(fits)) else { return Some(Member::Stranger) };
    let name = d.name.unwrap_or_default();
    Some(Member::Own { name: Private::new(&name[..name.floor_char_boundary(1024)]), username: Private::new(username) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const TENANT: &str = "11111111-2222-4333-8444-555555555555";
    const PERSON: &str = "99999999-8888-4777-8666-555555555555";

    fn of(v: &Value) -> Option<(String, String)> {
        let own = Own { tenant: TENANT.into(), app: PERSON.into() };
        match member(v.to_string().as_bytes(), PERSON, &own).expect("details") {
            Member::Own { name, username } => Some((name.expose().into(), username.expose().into())),
            Member::Stranger => None,
        }
    }

    fn colleague() -> Value {
        json!({"id": "29:1abc", "objectId": PERSON.to_uppercase(), "name": "Ada Example", "givenName": "Ada", "surname": "Example",
            "email": "Ada@example.org", "userPrincipalName": "ada@corp.example.org", "tenantId": TENANT})
    }

    #[test]
    fn a_colleague_is_known_by_the_sign_in_name() {
        let named = Some(("Ada Example".into(), "Ada@example.org".into()));
        assert_eq!(of(&json!([colleague()])), named);
        assert_eq!(of(&json!([{"id": format!("28:{PERSON}"), "name": "Bot"}, colleague()])), named);
        let mut c = colleague();
        c["aadObjectId"] = c["objectId"].take();
        c["email"].take();
        c["tenantId"].take();
        assert_eq!(of(&json!([c])), Some(("Ada Example".into(), "ada@corp.example.org".into())));
    }

    #[test]
    fn guests_and_people_who_cannot_be_recognised_are_strangers() {
        for (field, value) in [
            ("userPrincipalName", json!("ada_mail.example#EXT#@corp.example.org")), ("userPrincipalName", json!("ada#ext#@corp.example.org")),
            ("userPrincipalName", json!("ada#Ext#@corp.example.org")), ("userPrincipalName", json!(null)), ("userPrincipalName", json!(" ")),
            ("objectId", json!(TENANT)), ("objectId", json!(null)), ("aadObjectId", json!(TENANT)), ("tenantId", json!(PERSON)),
        ] {
            let mut c = colleague();
            c[field] = value.clone();
            assert_eq!(of(&json!([c])), None, "{field} {value}");
        }
        assert_eq!(of(&json!([])), None);
        // a chat that others read too
        for other in [json!({"objectId": TENANT, "userPrincipalName": "b@example.org"}), json!({"id": "28:x"}), colleague()] {
            assert_eq!(of(&json!([other, colleague()])), None);
        }
        let own = Own { tenant: TENANT.into(), app: PERSON.into() };
        for failed in ["", "{}", "<html>", "[1]", "{\"error\":{}}"] {
            assert!(member(failed.as_bytes(), PERSON, &own).is_none(), "{failed}");
        }
    }
}
