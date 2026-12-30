//! Background loops, and the [`driver`] that carries out what the controller
//! decides. Nothing in here touches the render path.
//!
//! The loops all follow the same shape: sleep on the **background** executor, do
//! the blocking work there, then hand the result to the
//! [`Controller`](crate::controller::Controller) on the UI thread. The deck
//! observes it, so no loop knows about the window.

pub mod driver;
pub mod eco;
pub mod foreground;
pub mod gamepad;
pub mod stats;
pub mod tray;
