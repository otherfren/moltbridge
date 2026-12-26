//! Local state: one redb file, every value sealed, every record key an HMAC.

mod answers;
mod db;
mod operator;
mod records;
mod seal;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use answers::Killed;
pub use answers::{is_full, Sweep, MAP_KEPT, SHELF_BYTES, SHELF_KEPT, SHELF_MAX};
pub use db::Store;
pub(crate) use db::door_key_id;
pub use db::mode;
pub use db::index::{IndexCheck, Unfinished};
pub(crate) use db::{backup, unix_now, Snapshot, Switch, Tx};
pub use operator::{Keys, Lineage, Overview, Removal};
pub use records::{
    BatchResult, Bot, Cursor, Customer, CustomerState, DoorKey, Dropped, Ended, InboxRecord, InboxState,
    IntakeOp, IntakeResult, IntakeStep, NewAnswer, NewMessage, Note, Outcome, OutboxRecord, Part, PartMark, Profile,
    Redeemed, Report, RequestRecord, Shelved, StoredBody, Unclaimed, WaitingCap, NOBODY,
};
pub(crate) use seal::{check_private, hex};
pub use seal::{create_key_file, IdempotencyKey, Private, TelegramId};

pub(crate) const ADMISSION_STOPPED: &str = "Admission stopped - use export --undo to resume.";

pub type Result<T> = std::result::Result<T, Error>;

/// No variant carries record content.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("database: {0}")]
    Db(Box<redb::Error>),
    #[error("{0}")]
    Backup(&'static str),
    #[error("{0}")]
    Export(&'static str),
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
    #[error("stopped while making the index")]
    Stopped,
    #[error("no store in the data directory")]
    Missing,
    #[error("store schema {found}, this build knows {known}")]
    Schema { found: u32, known: u32 },
    #[error("record in {0} does not open: wrong key or changed data")]
    Unseal(&'static str),
    #[error("record in {0} is malformed")]
    Malformed(&'static str),
    #[error("records do not fit together")]
    Inconsistent,
    #[error("unknown {0}")]
    Unknown(&'static str),
    #[error("store belongs to another bot")]
    OtherBot,
    #[error("door key with another id")]
    OtherDoorKey,
    #[error("illegal transition: {0}")]
    Illegal(&'static str),
    /// Something changed since the operator looked.
    #[error("not what was decided on: now it is {0}")]
    Stale(Keys),
}

impl Error {
    /// Stays until an operator repairs or replaces something.
    pub fn is_lasting(&self) -> bool {
        let io = |e: &std::io::Error| e.kind() == std::io::ErrorKind::InvalidData;
        match self {
            Error::Io(e) => io(e),
            Error::Db(e) => match &**e {
                redb::Error::Io(e) => io(e),
                redb::Error::Corrupted(_) | redb::Error::UpgradeRequired(_) | redb::Error::RepairAborted => true,
                _ => false,
            },
            Error::Inconsistent | Error::Export(_) | Error::Backup(_) | Error::KeyFile(_) | Error::DataDir(_) => true,
            Error::Exists | Error::Missing | Error::Schema { .. } => true,
            Error::Unseal(_) | Error::Malformed(_) | Error::OtherBot | Error::OtherDoorKey => true,
            Error::Random | Error::Locked | Error::Stopped | Error::Unknown(_) | Error::Illegal(_) | Error::Stale(_) => false,
        }
    }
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
