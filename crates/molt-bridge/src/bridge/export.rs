use serde::Serialize;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::{hex, put};
use crate::store::{Customer, CustomerState, Private};

#[derive(Serialize)]
pub(crate) struct Export {
    format: &'static str,
    salt: String,
    provider: &'static str,
    account: String,
    pub made_at: i64,
    pub customers: Vec<Exported>,
    pub digest: String,
}

#[derive(Serialize)]
pub(crate) struct Exported {
    context: String,
    state: CustomerState,
    reachable: bool,
    name: String,
    username: Option<Private>,
}

impl Export {
    pub fn build(bot: i64, made_at: i64, salt: [u8; 32], rows: Vec<Customer>) -> Result<Self, &'static str> {
        let customers = Self::rows(rows)?;
        let mut list = Export {
            format: "molt-customer-export-v1", salt: hex(&salt), provider: "telegram", account: bot.to_string(),
            made_at, customers, digest: String::new(),
        };
        list.digest = hex(&Sha256::digest(list.bytes(&salt).as_slice()));
        Ok(list)
    }

    pub(crate) fn rows(rows: Vec<Customer>) -> Result<Vec<Exported>, &'static str> {
        if rows.len() > 1024 {
            return Err("export limit: 1024 customers");
        }
        let mut customers = Vec::with_capacity(rows.len());
        for c in rows {
            let mut name = c.profile.first_name.expose().to_owned();
            if let Some(last) = c.profile.last_name.filter(|s| !s.expose().is_empty()) {
                if !name.is_empty() {
                    name.push(' ');
                }
                name.push_str(last.expose());
            }
            if name.len() > 1024 {
                return Err("export limit: 1024 bytes per name");
            }
            let username = c.profile.username.filter(|s| !s.expose().is_empty());
            if let Some(user) = &username {
                if user.expose().len() > 64 {
                    return Err("export limit: 64 bytes per username");
                }
                if user.expose().starts_with('@') {
                    return Err("invalid export username");
                }
            }
            let reachable = c.state != CustomerState::Left;
            let state = if reachable { c.state } else { CustomerState::Active };
            customers.push(Exported { context: c.user_id.0.to_string(), state, reachable, name, username });
        }
        customers.sort_unstable_by(|a, b| a.context.cmp(&b.context));
        Ok(customers)
    }

    fn bytes(&self, salt: &[u8; 32]) -> Zeroizing<Vec<u8>> {
        let mut out = Zeroizing::new(Vec::new());
        put(&mut out, self.format);
        put(&mut out, salt);
        put(&mut out, self.provider);
        put(&mut out, &self.account);
        put(&mut out, self.made_at.to_le_bytes());
        put(&mut out, (self.customers.len() as u32).to_le_bytes());
        for c in &self.customers {
            put(&mut out, &c.context);
            put(&mut out, [if c.state == CustomerState::Blocked { 2 } else { 1 }]);
            put(&mut out, [u8::from(c.reachable)]);
            put(&mut out, &c.name);
            put(&mut out, c.username.as_ref().map_or("", Private::expose));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Profile, TelegramId};
    use serde_json::Value;

    fn customer(id: i64, state: CustomerState, first: &str, last: Option<&str>, user: Option<&str>) -> Customer {
        let profile = Profile {
            first_name: Private::new(first), last_name: last.map(Private::new), username: user.map(Private::new),
        };
        Customer { user_id: TelegramId(id), state, profile }
    }

    #[test]
    fn export_vector() {
        let doc = include_str!("../../../../docs/05_customer_export.md");
        let block = |tag| doc.split_once(tag).expect("block").1.split_once("```").expect("end").0;
        let expected: Value = serde_json::from_str(block("```json")).expect("vector");
        let salt = std::array::from_fn(|i| i as u8);
        let customers = vec![
            customer(99, CustomerState::Blocked, "", None, None),
            customer(5000000001, CustomerState::Active, "Zoë", Some("Beispiel"), Some("zoe_example")),
            customer(1000000007, CustomerState::Left, "Ann", None, None),
        ];
        let list = Export::build(110201543, 1798200000, salt, customers).expect("export");
        assert_eq!(hex(&list.bytes(&salt)), block("```text").lines().collect::<String>());
        assert_eq!(list.digest, expected["digest"]);
        assert_eq!(serde_json::to_value(list).expect("json"), expected);
    }

    #[test]
    fn export_limits() {
        let c = customer(99, CustomerState::Active, "Private", None, None);
        let mut rows = vec![c; 1025];
        for (i, row) in rows.iter_mut().enumerate() {
            row.user_id = TelegramId(i as i64 + 1);
        }
        let build = |rows| Export::build(42, 123, [0; 32], rows);
        assert_eq!(build(rows.clone()).err(), Some("export limit: 1024 customers"));
        rows.pop();
        assert_eq!(build(rows).expect("at limit").customers.len(), 1024);
        let long = customer(99, CustomerState::Active, &"é".repeat(512), Some("X"), None);
        assert_eq!(build(vec![long]).err(), Some("export limit: 1024 bytes per name"));
        let long = customer(99, CustomerState::Active, "Private", None, Some(&"x".repeat(65)));
        assert_eq!(build(vec![long]).err(), Some("export limit: 64 bytes per username"));
    }
}
