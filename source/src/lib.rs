//! RGB GUI: device model, transports, drivers and the I/O worker. The UI lives in `main.rs`.

pub mod config;
pub mod devices;
pub mod fand;
pub mod filter;
pub mod hidpp;
pub mod instance;
pub mod model;
pub mod notify;
pub mod nvml;
pub mod restore;
pub mod resume;
pub mod scene;
pub mod signals;
pub mod transport;
pub mod worker;
