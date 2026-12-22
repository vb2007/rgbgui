//! `rgbgui-fand`, the root helper that owns every fan write (#186; design on #75).
//!
//! The GUI never writes a fan: it can't guarantee a restore if it crashes. The helper runs as
//! a systemd service and talks JSON lines on a socket in the `rgbgui` group. It keeps the
//! curves itself and applies them every second whether or not the GUI runs.
//!
//! - [`control`]: the rules, as one pure step.

pub mod control;
