use std::sync::Arc;
use std::time::Duration;

use bluer::UuidExt;
use bluer::adv::Advertisement;
use bytes::Bytes;
use once_cell::sync::Lazy;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::hdl::{BleScanSuppressor, Visibility, scanning_suppressed};

/// Rings when a connection has consumed the receiver advertisement and the
/// link is gone, so [`ReceiverAdvertiser`] should put a fresh one on the air.
/// See [`request_advert_cycle`].
static ADV_CYCLE: Lazy<Notify> = Lazy::new(Notify::new);

/// Ask the [`ReceiverAdvertiser`] to drop its current registration and put up
/// a fresh one.
///
/// The GATT server calls this after a weave session's peer disconnects: a
/// connectable advertising set is consumed by the connection that opened the
/// session, and BlueZ gives us no signal of that -- `ActiveInstances` keeps
/// counting the registration while the controller no longer broadcasts it.
/// The session itself is the only reliable evidence.
pub(crate) fn request_advert_cycle() {
    ADV_CYCLE.notify_one();
}

const SERVICE_DATA: Bytes = Bytes::from_static(&[
    252, 18, 142, 1, 66, 0, 0, 0, 0, 0, 0, 0, 0, 0, 191, 45, 91, 160, 225, 216, 117, 36, 202, 0,
]);

const INNER_NAME: &str = "BleAdvertiser";

#[derive(Debug, Clone)]
pub struct BleAdvertiser {
    adapter: Arc<bluer::Adapter>,
}

impl BleAdvertiser {
    pub async fn new() -> Result<Self, anyhow::Error> {
        let session = bluer::Session::new().await?;
        let adapter = session.default_adapter().await?;
        adapter.set_powered(true).await?;

        Ok(Self {
            adapter: Arc::new(adapter),
        })
    }

    pub async fn run(&self, ctk: CancellationToken) -> Result<(), anyhow::Error> {
        info!(
            "{INNER_NAME}: advertising on Bluetooth adapter {} with address {}",
            self.adapter.name(),
            self.adapter.address().await?
        );

        // Nothing needs the BLE scanner while we're the one sharing -- targets
        // are found over mDNS -- and scanning would take airtime away from this
        // advertisement and pause it outright under LL privacy.
        let _suppressor = BleScanSuppressor::new();

        let service_uuid = Uuid::from_u16(0xFE2C);
        let handle = self
            .adapter
            .advertise(self.get_advertisement(service_uuid, SERVICE_DATA))
            .await?;
        ctk.cancelled().await;
        info!("{INNER_NAME}: tracker cancelled, returning");
        drop(handle);

        Ok(())
    }

    fn get_advertisement(&self, service_uuid: Uuid, adv_data: Bytes) -> Advertisement {
        Advertisement {
            advertisement_type: bluer::adv::Type::Broadcast,
            service_data: [(service_uuid, adv_data.into())].into(),
            ..Default::default()
        }
    }
}

// ----------------------------------------------------------------------------
// QuickShare *receiver* discovery over BLE (service UUID 0xFEF3).
//
// Unlike `BleAdvertiser` (which emits the 0xFE2C "I want to send" FastInit
// beacon during the discovery/send phase), this advertises the device as a
// discoverable Nearby Connections *endpoint* so a phone that has dropped off
// Wi-Fi during its browse phase (the Pixel "AirDrop update" behaviour) can
// still list us as a target. Once the user selects us, the phone reconnects to
// Wi-Fi and the transfer completes over the normal Wi-Fi-LAN (mDNS + TCP) path,
// which is why the advertised endpoint_id MUST match the one used by MDnsServer.
//
// The byte layout was reverse-engineered from a live capture of a Pixel 9 Pro
// advertising in "Everyone" mode. The identity/MAC/trailing-presence segments
// are reused verbatim from that capture (they are not validated for discovery);
// only the endpoint_id, device name and the length fields vary.
const RX_INNER_NAME: &str = "ReceiverAdvertiser";
const QS_SERVICE_UUID: u16 = 0xFEF3;
pub use crate::hdl::ble_proto::{
    build_advertisement_header, header_without_extended_bit, receiver_service_data,
};

#[derive(Debug, Clone)]
pub struct ReceiverAdvertiser {
    adapter: Arc<bluer::Adapter>,
    /// The advertising instances to keep on the air: `(label, service_data)`.
    /// In the default `dual` mode this is Google's own layout -- the full
    /// advertisement as an extended instance for modern phones (parsed straight
    /// off the air, no GATT fetch) plus the 15-byte legacy header, with its
    /// extended bit set, for phones that can't scan extended advertisements.
    payloads: Vec<(&'static str, Vec<u8>)>,
    /// Length of the slot-0 advertisement, for the startup log.
    slot0_len: usize,
    /// "dual", "header" or "full"; for logging only.
    mode: &'static str,
}

impl ReceiverAdvertiser {
    pub async fn new(
        endpoint_id: [u8; 4],
        device_type: u8,
        device_name: &str,
        l2cap_psm: Option<u16>,
    ) -> Result<Self, anyhow::Error> {
        let session = bluer::Session::new().await?;
        let adapter = session.default_adapter().await?;
        adapter.set_powered(true).await?;

        let full_advert = receiver_service_data(endpoint_id, device_type, device_name, l2cap_psm);
        // `PACKET_BLE_ADVERT` picks the layout: `dual` (default), `header`
        // (15-byte header only, everything via GATT fetch), or `full` (the
        // whole advertisement as one extended instance, the original layout).
        let mode_var = std::env::var("PACKET_BLE_ADVERT").unwrap_or_default();
        let (mode, payloads): (&'static str, Vec<(&'static str, Vec<u8>)>) =
            if mode_var.eq_ignore_ascii_case("full") {
                ("full", vec![("full", full_advert.clone())])
            } else if mode_var.eq_ignore_ascii_case("header") {
                (
                    "header",
                    vec![(
                        "header",
                        build_advertisement_header(&full_advert, false, l2cap_psm),
                    )],
                )
            } else {
                (
                    "dual",
                    vec![
                        ("full", full_advert.clone()),
                        (
                            "header",
                            build_advertisement_header(&full_advert, true, l2cap_psm),
                        ),
                    ],
                )
            };

        Ok(Self {
            adapter: Arc::new(adapter),
            payloads,
            slot0_len: full_advert.len(),
            mode,
        })
    }

    /// Backstop re-registration while idle. The event hooks (weave session
    /// end, slot-0 fetch end) cover the real consumption cases, and every
    /// refresh costs a sub-second off-air gap plus an on-lost flicker on
    /// phones, so this only guards against cases nothing else caught.
    const REFRESH: Duration = Duration::from_secs(180);
    /// How often the held registration is checked against the adapter's
    /// active-instance count while idle.
    const WATCH: Duration = Duration::from_secs(20);
    /// Hard cap on one RegisterAdvertisement round-trip. bluer's own D-Bus
    /// timeout is 120s, and a hung call parked the advertiser for good once --
    /// with zero instances on the air and no error logged.
    const REGISTER_TIMEOUT: Duration = Duration::from_secs(15);
    /// Delay before retrying a registration that outright failed.
    const RETRY: Duration = Duration::from_secs(3);
    /// Pause between dropping a consumed registration and registering anew.
    /// Generous on purpose: the unregisters run as spawned background tasks,
    /// and re-registering while they're still mid-flight on the same D-Bus
    /// session once raced the whole process into a silent lockup.
    const CYCLE_GRACE: Duration = Duration::from_millis(1500);

    pub async fn run(
        &self,
        mut visibility: watch::Receiver<Visibility>,
        ctk: CancellationToken,
    ) -> Result<(), anyhow::Error> {
        info!(
            "{RX_INNER_NAME}: advertising QuickShare receiver (0x{QS_SERVICE_UUID:04X}, mode={}, instances=[{}], {}-byte slot-0 advertisement) on adapter {} ({})",
            self.mode,
            self.payloads
                .iter()
                .map(|(name, data)| format!("{name}:{}B", data.len()))
                .collect::<Vec<_>>()
                .join(", "),
            self.slot0_len,
            self.adapter.name(),
            self.adapter.address().await?
        );

        loop {
            // Honour the visibility toggle. While "Hidden from everyone"
            // (Invisible), keep no advertisement on the air -- the same way
            // mDNS unregisters -- so the device is genuinely undiscoverable.
            // Idle here until the user turns visible again (or the tracker is
            // cancelled). This also covers starting up Invisible: nothing is
            // advertised until visibility flips.
            while *visibility.borrow_and_update() == Visibility::Invisible {
                info!("{RX_INNER_NAME}: visibility is Invisible; advertisement off");
                tokio::select! {
                    _ = ctk.cancelled() => {
                        info!("{RX_INNER_NAME}: tracker cancelled, returning");
                        return Ok(());
                    }
                    changed = visibility.changed() => {
                        // Err means the sender was dropped (app shutting down).
                        if changed.is_err() {
                            return Ok(());
                        }
                    }
                }
            }

            // Register, retrying failures (some controllers refuse a new
            // connectable set while a previous LE connection is still winding
            // down).
            let handles = loop {
                match self.register_all().await {
                    Ok(handles) => break handles,
                    Err(e) => {
                        warn!("{RX_INNER_NAME}: advertise failed ({e}); retrying");
                        tokio::select! {
                            _ = ctk.cancelled() => {
                                info!("{RX_INNER_NAME}: tracker cancelled, returning");
                                return Ok(());
                            }
                            _ = tokio::time::sleep(Self::RETRY) => {}
                        }
                    }
                }
            };

            // Hold the registration until there's a reason to replace it.
            let held_since = tokio::time::Instant::now();
            loop {
                tokio::select! {
                    _ = ctk.cancelled() => {
                        info!("{RX_INNER_NAME}: tracker cancelled, returning");
                        return Ok(());
                    }
                    _ = ADV_CYCLE.notified() => {
                        debug!("{RX_INNER_NAME}: advertisement consumed by a connection; cycling");
                        break;
                    }
                    changed = visibility.changed() => {
                        if changed.is_err() {
                            return Ok(());
                        }
                        if *visibility.borrow() == Visibility::Invisible {
                            info!("{RX_INNER_NAME}: visibility -> Invisible; taking the advertisement off the air");
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Self::WATCH) => {
                        // Watchdog: instances vanishing under us (a bluetoothd
                        // restart, a Release we never saw) would otherwise go
                        // unnoticed -- the handles we hold don't know.
                        let live = self.adapter.active_advertising_instances().await.unwrap_or(0);
                        if (live as usize) < handles.len() {
                            warn!(
                                "{RX_INNER_NAME}: only {live} advertising instance(s) on the adapter, expected {}; re-registering",
                                handles.len()
                            );
                            break;
                        }
                        // Leave the registration alone while a session or an
                        // outgoing share has the radio -- swapping it out from
                        // under a phone mid-connect is worse than advertising
                        // stale for a while.
                        if held_since.elapsed() >= Self::REFRESH && !scanning_suppressed() {
                            debug!("{RX_INNER_NAME}: refreshing the advertisement");
                            break;
                        }
                    }
                }
            }

            // Full drop-then-register cycle. Registering the replacement first
            // and dropping the old one after sounds seamless, but it's exactly
            // what created phantom registrations: a connectable set registered
            // while the phone's connection was still up is accepted by
            // bluetoothd yet may never be enabled by the controller, and
            // nothing ever retries the enable. The sub-second gap of a clean
            // cycle is invisible next to the phone's scan interval.
            drop(handles);
            tokio::select! {
                _ = ctk.cancelled() => {
                    info!("{RX_INNER_NAME}: tracker cancelled, returning");
                    return Ok(());
                }
                _ = tokio::time::sleep(Self::CYCLE_GRACE) => {}
            }
        }
    }

    /// Registers every payload as its own advertising instance. Partial
    /// success is fine (logged); only zero instances is an error.
    async fn register_all(&self) -> Result<Vec<bluer::adv::AdvertisementHandle>, anyhow::Error> {
        let mut handles = Vec::with_capacity(self.payloads.len());
        // Whether the extended `full` instance is missing from the air. An
        // adapter without LE extended advertising (Bluetooth 4.x) refuses it,
        // and a header that still claims an extended copy makes phones wait
        // for it instead of fetching slot 0 over GATT -- so the header that
        // follows must then say the truth.
        let mut full_missing = false;
        for (name, data) in &self.payloads {
            let legacy_header;
            let data = if *name == "header" && full_missing {
                info!(
                    "{RX_INNER_NAME}: no extended advertisement on the air; advertising the header without the extended bit so phones fetch slot 0 over GATT"
                );
                legacy_header = header_without_extended_bit(data);
                &legacy_header
            } else {
                data
            };
            match self.register(data).await {
                Ok(handle) => handles.push(handle),
                Err(e) => {
                    warn!("{RX_INNER_NAME}: couldn't register the {name} advertisement: {e}");
                    if *name == "full" {
                        full_missing = true;
                    }
                }
            }
        }
        if handles.is_empty() {
            return Err(anyhow::anyhow!(
                "no advertising instance could be registered"
            ));
        }
        Ok(handles)
    }

    async fn register(
        &self,
        data: &[u8],
    ) -> Result<bluer::adv::AdvertisementHandle, anyhow::Error> {
        let uuid = Uuid::from_u16(QS_SERVICE_UUID);
        let build = |fast: bool| Advertisement {
            // Connectable, matching how the phone advertises as a receiver.
            advertisement_type: bluer::adv::Type::Peripheral,
            service_data: [(uuid, data.to_vec())].into(),
            discoverable: Some(true),
            // Advertise fast so the phone discovers and connects quickly
            // (BlueZ defaults to a slow ~1-2s interval).
            min_interval: fast.then(|| Duration::from_millis(100)),
            max_interval: fast.then(|| Duration::from_millis(150)),
            ..Default::default()
        };

        match self.advertise_bounded(build(true)).await {
            Ok(handle) => Ok(handle),
            Err(e) => {
                // Min/MaxInterval are experimental in BlueZ and a daemon
                // started without `-E` may refuse them. Advertising slowly
                // beats not advertising at all.
                debug!(
                    "{RX_INNER_NAME}: the adapter wouldn't take a fast advertising interval ({e}); using BlueZ defaults"
                );
                self.advertise_bounded(build(false)).await
            }
        }
    }

    /// `Adapter::advertise` with a hard deadline: dropping the timed-out
    /// future abandons the D-Bus call, so a wedged bluetoothd round-trip
    /// costs one retry instead of parking the advertiser forever.
    async fn advertise_bounded(
        &self,
        adv: Advertisement,
    ) -> Result<bluer::adv::AdvertisementHandle, anyhow::Error> {
        match tokio::time::timeout(Self::REGISTER_TIMEOUT, self.adapter.advertise(adv)).await {
            Ok(result) => Ok(result?),
            Err(_) => Err(anyhow::anyhow!(
                "RegisterAdvertisement didn't answer within {:?}",
                Self::REGISTER_TIMEOUT
            )),
        }
    }
}
