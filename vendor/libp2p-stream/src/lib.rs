#![doc = include_str!("../README.md")]

mod behaviour;
mod control;
mod handler;
mod lanes;
mod shared;
mod upgrade;

pub use behaviour::{AlreadyRegistered, Behaviour};
pub use control::{Control, IncomingStreams, OpenStreamError};
