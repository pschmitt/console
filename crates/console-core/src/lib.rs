//! Remote consoles from one configuration: VNC endpoints, the serial,
//! log and graphical consoles of OpenStack servers and OCI instances, and
//! commands that run on the terminal.
//!
//! * [`config`] reads the configuration and resolves a console by name;
//! * [`discovery`] adds the servers and instances the providers report;
//! * [`endpoint`] holds the checked graphical endpoints and their secrets;
//! * [`search`] finds the hosts of every cloud login that are not listed;
//! * [`serial`] and [`oci`] run text consoles on the current terminal;
//! * [`viewer`] (feature `viewer`) shows a graphical console in a ratatui
//!   pane with the Kitty graphics protocol;
//! * [`scrcpy`] shows an Android device's screen through adb and scrcpy;
//! * [`vnc`] is the RFB client underneath.
//!
//! The RFB client and the Kitty renderer are adapted from desktui and
//! vnc-rs (MIT; see the notices next to their sources).

pub mod bmc;
pub mod config;
pub mod discovery;
pub mod endpoint;
pub mod ipmi;
pub mod oci;
pub mod openstack;
pub mod pikvm;
pub mod power;
pub mod progress;
pub mod scrcpy;
pub mod search;
pub mod serial;
pub mod ssh;
pub mod terminal;
pub mod util;
#[cfg(feature = "viewer")]
pub mod viewer;
pub mod vnc;

pub use config::{Config, Console, Kind, Target, View, ViewKind};
pub use endpoint::{Secret, VncEndpoint, VncSource};

#[cfg(feature = "viewer")]
mod rdp;
