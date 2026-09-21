//! Pure domain logic: no I/O, no jcode, no Tauri.
//!
//! These rules predate the jcode migration and survive it unchanged
//! (contract §7): grid validation, the visibility display projection, and the
//! hardcoded Magic Words.

pub mod grid;
pub mod magic_words;
pub mod visibility;
