//! The REST calls of a DAO's Consulate that a bridge needs. Contract: "Client guide" in
//! `docs_archive/consulate/consulate.md` of MoltRepublic.

mod api;
mod types;

pub use api::{Api, Doubt, Error};
pub use types::{Accepted, Answer, DaoMessage, Entry, Queue, RequestResult, RequestStatus, Status};
