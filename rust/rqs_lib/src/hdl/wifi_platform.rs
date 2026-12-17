//! Platform Wi-Fi operations for the bandwidth upgrade: joining a
//! peer-hosted network and hosting one of our own.
//!
//! On Linux (experimental) the inbound BWU code calls NetworkManager
//! directly (`hotspot.rs`); everywhere else -- Android in particular -- the
//! host registers a [`WifiPlatform`] (the Kotlin bridge, over JNI) and the
//! same negotiation logic drives it. The returned guard keeps the network
//! alive for the transfer; dropping it leaves/tears it down.

use std::any::Any;
use std::future::Future;
use std::net::Ipv4Addr;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use once_cell::sync::Lazy;

/// Guards are `Send + Sync`: they live inside `InboundRequest`, whose
/// futures are spawned and therefore must be `Send` (which requires the
/// request itself to be `Sync`).
///
/// A Wi-Fi network we host for a bandwidth upgrade, with the credentials to
/// offer the peer. `guard` keeps it up; drop tears it down.
pub struct HostedNetwork {
    pub ssid: String,
    pub password: String,
    pub gateway: Ipv4Addr,
    pub frequency: i32,
    pub guard: Box<dyn Any + Send + Sync>,
}

impl std::fmt::Debug for HostedNetwork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the password.
        f.debug_struct("HostedNetwork")
            .field("ssid", &self.ssid)
            .field("gateway", &self.gateway)
            .field("frequency", &self.frequency)
            .finish_non_exhaustive()
    }
}

/// Host-provided Wi-Fi join/host operations. Implementations may block
/// (the Android one makes a blocking JNI call into Kotlin, which waits on
/// `WifiP2pManager`/`WifiNetworkSpecifier` with its own timeout), so the
/// futures they return must do that work off the async runtime's workers
/// (e.g. `tokio::task::spawn_blocking`).
pub trait WifiPlatform: Send + Sync {
    /// Join the peer-hosted network `ssid`/`password` and wait for an IPv4
    /// address. The returned guard keeps the membership; drop leaves it.
    fn join<'a>(
        &'a self,
        ssid: &'a str,
        password: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn Any + Send + Sync>, anyhow::Error>> + Send + 'a>>;

    /// Host a network for the peer to join, returning its credentials.
    fn host<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<HostedNetwork, anyhow::Error>> + Send + 'a>>;
}

static WIFI_PLATFORM: Lazy<RwLock<Option<Arc<dyn WifiPlatform>>>> =
    Lazy::new(|| RwLock::new(None));

/// Register (or clear, with `None`) the process-wide Wi-Fi platform.
pub fn set_wifi_platform(platform: Option<Arc<dyn WifiPlatform>>) {
    *WIFI_PLATFORM.write().unwrap() = platform;
}

/// The registered Wi-Fi platform, if any.
pub fn wifi_platform() -> Option<Arc<dyn WifiPlatform>> {
    WIFI_PLATFORM.read().unwrap().clone()
}
