//! Local state: one redb file, every value sealed, every record key an HMAC.

mod answers;
mod db;
mod operator;
mod records;
mod seal;

#[cfg(test)]
mod tests;

pub use answers::{Sweep, MAP_KEPT};
pub use db::Store;
pub(crate) use db::unix_now;
pub use operator::Lineage;
pub use records::{
    BatchResult, Bot, Cursor, Customer, CustomerState, DoorKey, Dropped, Ended, InboxRecord, InboxState,
    IntakeOp, IntakeResult, IntakeStep, NewAnswer, NewMessage, Note, Outcome, OutboxRecord, Part, PartMark, Profile,
    Redeemed, Report, RequestRecord, StoredBody, Unclaimed, WaitingCap, NOBODY,
};
pub use seal::{create_key_file, IdempotencyKey, Private, TelegramId};

pub type Result<T> = std::result::Result<T, Error>;

/// No variant carries record content.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("database: {0}")]
    Db(Box<redb::Error>),
    #[error("no randomness from the system")]
    Random,
    #[error("key file refused: {0}")]
    KeyFile(&'static str),
    #[error("data directory refused: {0}")]
    DataDir(&'static str),
    #[error("data directory in use by another process")]
    Locked,
    #[error("store already exists")]
    Exists,
    #[error("no store in the data directory")]
    Missing,
    #[error("store schema {found}, this build knows {known}")]
    Schema { found: u32, known: u32 },
    #[error("record in {0} does not open: wrong key or changed data")]
    Unseal(&'static str),
    #[error("record in {0} is malformed")]
    Malformed(&'static str),
    #[error("unknown {0}")]
    Unknown(&'static str),
    #[error("store belongs to another bot")]
    OtherBot,
    #[error("door key with another id")]
    OtherDoorKey,
    #[error("illegal transition: {0}")]
    Illegal(&'static str),
}

macro_rules! from_redb {
    ($($e:ty),*) => {$(
        impl From<$e> for Error {
            fn from(e: $e) -> Self {
                Error::Db(Box::new(e.into()))
            }
        }
    )*};
}
from_redb!(
    redb::DatabaseError,
    redb::TransactionError,
    redb::TableError,
    redb::StorageError,
    redb::CommitError
);
