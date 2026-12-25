//! A moving one-against-one fight simulator and the search that finds how to
//! fly it. Pure computation: no I/O, no clock, no global state.

pub mod advice;
pub mod book;
pub mod craft;
pub mod inputs;
pub mod plans;
pub mod search;
pub mod sim;

#[cfg(test)]
mod tests;

pub use craft::Craft;
pub use sim::{Arena, End, Frame, Outcome, Plan, Start};
