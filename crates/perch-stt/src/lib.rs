//! Speech-to-text worker launcher (`perch stt-worker` -> pluggable `perch-stt-worker`
//! sidecar), private `DictationStore`, jargon post-normalizer, and corpus CLI.

pub mod corpus;
pub mod jargon;
pub mod store;
pub mod worker;

pub use corpus::{export_take, list_corpus, play_take, read_corpus_rows, write_manifest, CorpusRow};
pub use jargon::{normalize_jargon, JargonNormalizer};
pub use store::{
    dictation_dir_for, is_valid_take_id, wav_header, Destination, DictationStore, SttClient, Take,
    TakeStatus, WriteHandle,
};
pub use worker::run_stt_worker;
