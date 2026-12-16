//! Bluetooth adapters and devices over BlueZ.
//!
//! The shell holds no default agent, so pairing started by another device stays
//! with whatever handles it today. Its own agent exists only while it pairs.

pub mod agent;
pub mod backend;
pub mod bluez;
pub mod model;
pub mod service;

pub use backend::{AgentRequest, BluetoothBackend, BluetoothBackendEvent, BluetoothBackendRef};
pub use bluez::BluezBackend;
pub use model::{
    BluetoothCommand, BluetoothDevice, BluetoothEvent, BluetoothModel, DeviceActivity,
    PairingPrompt, PairingRequest,
};
pub use service::{BluetoothService, BluetoothServiceConfig};
