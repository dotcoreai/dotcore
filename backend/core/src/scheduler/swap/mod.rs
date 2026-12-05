//! Swap groups: making room for a sleeping member by pausing others that share its memory.
//!
//! A wake of a swap group member is planned from one snapshot of its node's memory, then run as a
//! swap that closes, drains and pauses the chosen members before it resumes the requested one.
//! Swaps run one at a time per node; other wakes there wait their turn.

mod plan;
mod queue;

pub(super) use queue::{SwapAction, SwapContext, SwapQueues};
