//! korg: Kirby's music organizer.
//!
//! The pipeline turns a tagged FLAC library into an Opus library: cover cleanup, synced
//! lyrics from LRCLIB, `opusenc` encoding and `rsgain` ReplayGain.

pub mod audio;
mod cd;
pub mod check;
pub mod cli;
pub mod cover;
pub mod encode;
pub mod fakes;
mod fetch;
pub mod fsutil;
pub mod gain;
pub mod grid;
pub mod lyrics;
mod machine;
pub mod pipeline;
pub mod tools;
pub mod ui;
