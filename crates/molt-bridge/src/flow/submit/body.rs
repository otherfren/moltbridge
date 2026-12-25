use serde::Serialize;

use crate::store::{InboxRecord, Outcome, Private, Profile};

#[derive(Serialize)]
struct Body<'a> {
    idempotency_key: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<&'a str>,
    json: Details<'a>,
}

#[derive(Serialize)]
struct Details<'a> {
    v: u8,
    source: &'static str,
    kind: &'static str,
    customer: Customer<'a>,
    /// Of an edit: when it was made.
    sent_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    edits: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    omitted: Option<&'a str>,
}

#[derive(Serialize)]
struct Customer<'a> {
    user_id: i64,
    first_name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<&'a str>,
}

/// The body for the door. Built once: what is known later does not change it.
pub(super) fn build(m: &InboxRecord, who: &Profile, edits: Option<&str>, reply_to: Option<&str>) -> Private {
    let body = Body {
        idempotency_key: m.key.as_str(),
        text: m.text.as_ref().map(Private::expose),
        json: Details {
            v: 1,
            source: "telegram",
            kind: if m.edit_date.is_some() { "edit" } else { "message" },
            customer: Customer {
                user_id: m.chat_id.0,
                first_name: who.first_name.expose(),
                last_name: who.last_name.as_ref().map(Private::expose),
                username: who.username.as_ref().map(Private::expose),
            },
            sent_at: m.edit_date.unwrap_or(m.date),
            edits,
            reply_to,
            omitted: m.omitted.as_deref(),
        },
    };
    Private::new(serde_json::to_string(&body).expect("strings and numbers"))
}

#[derive(Serialize)]
struct ReportBody<'a> {
    idempotency_key: &'a str,
    json: Delivery<'a>,
}

#[derive(Serialize)]
struct Delivery<'a> {
    v: u8,
    source: &'static str,
    kind: &'static str,
    outcome: Outcome,
    request: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    answer: Option<&'a str>,
    /// Instead of `answer`: a DAO message.
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a str>,
}

/// `None` for a customer's message.
pub(super) fn report_body(m: &InboxRecord) -> Option<Private> {
    let r = m.report.as_ref()?;
    let id = r.answer_id.as_deref();
    let json = Delivery {
        v: 1,
        source: "telegram",
        kind: "delivery",
        outcome: r.outcome,
        request: &r.request_id,
        answer: id.filter(|_| r.is_answer),
        message: id.filter(|_| !r.is_answer),
    };
    let body = ReportBody { idempotency_key: m.key.as_str(), json };
    Some(Private::new(serde_json::to_string(&body).expect("strings and numbers")))
}
