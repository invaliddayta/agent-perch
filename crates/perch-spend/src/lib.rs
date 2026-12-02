//! Incremental v3 cached spend accounting and bounded background spend service.
//! 100% parity with `web/spend*.ts` (`96f524f`).

pub mod accounts;
pub mod index;
pub mod service;

pub use accounts::{
    native_charges, select_history, Charge, ChargeKind, HistorySelection, NativeCharges,
    NativeSession,
};
pub use index::{
    spend_roster_key, IndexedSpend, OwnerSpend, SpendIndex, CHUNK, MAX_BYTES, MAX_CACHE, MAX_DOCS,
    MAX_FILE, MAX_FILE_ROWS, MAX_LINE, MAX_NAMES, MAX_ROWS,
};
pub use perch_types::{SpendIndexStatus, SpendOwner, SpendSnapshot};
pub use service::{
    ClockFn, Disposer, SpendReply, SpendService, StartFn, UpdateFn, DEFAULT_DEADLINE,
    DEFAULT_WATCHDOG_TIMEOUT, STALE_AFTER_MS,
};
