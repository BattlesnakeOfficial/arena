//! The map layer (DEV-2147). In this commit only the RNG contract lives
//! here; the `GameMap` trait, registry and the four map impls land in the
//! layer commit.
//!
//! See `rng.rs`'s module docs for the stream-preservation rules.

pub mod rng;

pub use rng::{MapRand, MapRng, MaxRand, MinRand, shuffle_slice};
