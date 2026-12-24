//! Images are verified before anything parses them, and parsed only by a separate process.

pub mod inspect;
mod service;

pub use service::new;
