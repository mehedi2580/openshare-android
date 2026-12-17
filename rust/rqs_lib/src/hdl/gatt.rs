use std::sync::Arc;
use std::time::Duration;

use bluer::gatt::local::{
    Application, Characteristic, CharacteristicNotifier, CharacteristicNotify,
    CharacteristicNotifyMethod, CharacteristicRead, CharacteristicWrite, CharacteristicWriteMethod,
    Service,
};
use bluer::{Adapter, Address, Uuid, UuidExt};
use tokio::sync::Mutex;
use tokio::sync::broadcast::Sender;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::channel::ChannelMessage;
use crate::hdl::ble_proto::{
    LIVENESS_TICK, WEAVE_CMD_CONN_REQUEST, WEAVE_CMD_MASK, WEAVE_CONTROL, run_weave_session,
};
use crate::hdl::{BleScanSuppressor, request_advert_cycle};

const INNER_NAME: &str = "ReceiverGattServer";

// Nearby Connections copresence GATT service + advertisement slot-0 characteristic.
const QS_GATT_SERVICE: u16 = 0xFEF3;
const QS_ADV_SLOT0_UUID: &str = "00000000-0000-3000-8000-000000000000";
// BLE-"weave" GATT socket characteristics (Apple GNS* client code):
// ToPeripheral = phone -> us (write), FromPeripheral = us -> phone (notify).
const QS_WEAVE_TO_PERIPHERAL: &str = "00000100-0004-1000-8000-001a11000101";
const QS_WEAVE_FROM_PERIPHERAL: &str = "00000100-0004-1000-8000-001a11000102";

/// How long a new notification session waits for a superseded one to unwind.
const EVICT_TIMEOUT: Duration = Duration::from_secs(2);
/// How long to wait for a finished session's peer to drop its LE connection
/// before cycling the advertisement anyway.
const PEER_GONE_WAIT: Duration = Duration::from_secs(15);
/// How often the peer's connection state is checked during that wait.
const PEER_GONE_POLL: Duration = Duration::from_millis(500);
/// Teardown grace when the session never learnt who its peer was.
const PEER_GONE_FALLBACK: Duration = Duration::from_secs(2);

/// The phone's writes to the weave characteristic, and the session consuming
/// them.
///
/// One `ReceiverGattServer` serves every connection for the lifetime of the
/// app, so this gets replaced wholesale when a session ends: whatever the
/// previous connection left queued is dropped along with the old channel rather
/// than being fed to the next connection's weave parser as if it were the start
/// of its stream.
struct WeaveChannel {
    tx: UnboundedSender<(Address, Vec<u8>)>,
    rx: Option<UnboundedReceiver<(Address, Vec<u8>)>>,
    /// Cancels whichever session currently holds `rx`.
    ctk: CancellationToken,
}

impl WeaveChannel {
    fn new() -> Self {
        let (tx, rx) = unbounded_channel();
        Self {
            tx,
            rx: Some(rx),
            ctk: CancellationToken::new(),
        }
    }
}

pub struct ReceiverGattServer {
    adapter: Arc<Adapter>,
    advertisement: Vec<u8>,
    sender: Sender<ChannelMessage>,
    tcp_port: u16,
}

impl ReceiverGattServer {
    pub async fn new(
        advertisement: Vec<u8>,
        sender: Sender<ChannelMessage>,
        tcp_port: u16,
    ) -> Result<Self, anyhow::Error> {
        let session = bluer::Session::new().await?;
        let adapter = session.default_adapter().await?;
        adapter.set_powered(true).await?;

        Ok(Self {
            adapter: Arc::new(adapter),
            advertisement,
            sender,
            tcp_port,
        })
    }

    pub async fn run(&self, ctk: CancellationToken) -> Result<(), anyhow::Error> {
        let service_uuid = Uuid::from_u16(QS_GATT_SERVICE);
        let slot0: Uuid = QS_ADV_SLOT0_UUID.parse()?;
        let weave_write: Uuid = QS_WEAVE_TO_PERIPHERAL.parse()?;
        let weave_notify: Uuid = QS_WEAVE_FROM_PERIPHERAL.parse()?;
        let advert = self.advertisement.clone();
        let local_eid = crate::hdl::ble_proto::endpoint_id_from_service_data(&advert);

        // Weave packets written by the phone to 0101 are forwarded to the notify
        // task (which owns the notifier needed to reply on 0102).
        let chan = Arc::new(Mutex::new(WeaveChannel::new()));
        let write_chan = chan.clone();
        let sender = self.sender.clone();
        let tcp_port = self.tcp_port;
        let adapter = self.adapter.clone();
        let slot0_adapter = self.adapter.clone();
        // Devices whose slot-0 connection we're already waiting out (a long
        // read arrives as several chunked requests; one waiter is enough).
        let slot0_pending: Arc<std::sync::Mutex<std::collections::HashSet<Address>>> =
            Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));

        let app = Application {
            services: vec![Service {
                uuid: service_uuid,
                primary: true,
                characteristics: vec![
                    Characteristic {
                        uuid: slot0,
                        read: Some(CharacteristicRead {
                            read: true,
                            fun: Box::new(move |req| {
                                let advert = advert.clone();
                                let adapter = slot0_adapter.clone();
                                let pending = slot0_pending.clone();
                                Box::pin(async move {
                                    let addr = req.device_address;
                                    debug!(
                                        "{INNER_NAME}: slot0 advertisement read by {addr} ({} bytes)",
                                        advert.len()
                                    );
                                    // A slot-0 fetch is a *connection*, and it consumes
                                    // the connectable advertisement exactly like a weave
                                    // session's connection does. In header mode every
                                    // transfer starts with such a fetch, so without this
                                    // hook we'd be off the air at the precise moment the
                                    // phone comes back to connect for the transfer.
                                    let fresh = pending.lock().unwrap().insert(addr);
                                    if fresh {
                                        let pending = pending.clone();
                                        tokio::spawn(async move {
                                            cycle_advert_when_peer_gone(adapter, Some(addr)).await;
                                            pending.lock().unwrap().remove(&addr);
                                        });
                                    }
                                    Ok(advert)
                                })
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    Characteristic {
                        uuid: weave_write,
                        write: Some(CharacteristicWrite {
                            write: true,
                            // Write-with-response only: forces the phone to send weave
                            // packets serially so BlueZ delivers them to us in order.
                            write_without_response: false,
                            method: CharacteristicWriteMethod::Fun(Box::new(move |value, req| {
                                let write_chan = write_chan.clone();
                                Box::pin(async move {
                                    // Tag with the writer so a session can tell
                                    // its own peer's packets from a second
                                    // device's.
                                    let _ = write_chan
                                        .lock()
                                        .await
                                        .tx
                                        .send((req.device_address, value));
                                    Ok(())
                                })
                            })),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    Characteristic {
                        uuid: weave_notify,
                        notify: Some(CharacteristicNotify {
                            notify: true,
                            indicate: true,
                            method: CharacteristicNotifyMethod::Fun(Box::new(move |notifier| {
                                let chan = chan.clone();
                                let sender = sender.clone();
                                let adapter = adapter.clone();
                                Box::pin(async move {
                                    weave_session(
                                        notifier, chan, sender, tcp_port, adapter, local_eid,
                                    )
                                    .await;
                                })
                            })),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        };

        info!(
            "{INNER_NAME}: registering GATT service 0x{QS_GATT_SERVICE:04X} (slot0 {} bytes + weave socket)",
            self.advertisement.len()
        );
        let handle = self.adapter.serve_gatt_application(app).await?;
        ctk.cancelled().await;
        info!("{INNER_NAME}: tracker cancelled, returning");
        drop(handle);

        Ok(())
    }
}

/// Bridges the weave BLE socket to the (transport-generic) inbound handshake:
/// answers the Connection Request, then shuttles the `[hash][len][OfflineFrame]`
/// stream between the phone and an `InboundRequest` running over an in-memory duplex.
async fn weave_session(
    notifier: CharacteristicNotifier,
    chan: Arc<Mutex<WeaveChannel>>,
    sender: Sender<ChannelMessage>,
    tcp_port: u16,
    adapter: Arc<Adapter>,
    local_eid: Option<[u8; 4]>,
) {
    // Claim the packet stream for this session. A notification session starting
    // while another still holds it means the phone reconnected, so evict the
    // old one -- the new connection is the one the user is waiting on -- rather
    // than turning the new one away or, worse, parking on a lock behind a
    // session that will never end.
    let deadline = Instant::now() + EVICT_TIMEOUT;
    let mut evicting = false;
    let (mut rx, ctk) = loop {
        {
            let mut guard = chan.lock().await;
            if let Some(rx) = guard.rx.take() {
                let ctk = CancellationToken::new();
                guard.ctk = ctk.clone();
                break (rx, ctk);
            }
            if !evicting {
                debug!("{INNER_NAME}: weave: a session is still open, closing it");
                evicting = true;
            }
            guard.ctk.cancel();
        }
        if Instant::now() >= deadline {
            warn!(
                "{INNER_NAME}: weave: the previous session didn't release the socket, ignoring this one"
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    // Scanning would take airtime away from this link, and under LL privacy it
    // pauses our advertisement outright.
    let _suppressor = BleScanSuppressor::new();

    let peer = weave_session_adapter(notifier, &mut rx, ctk, sender, tcp_port, local_eid).await;

    // Hand a fresh channel back, dropping anything this connection left queued
    // along with the old one.
    *chan.lock().await = WeaveChannel::new();
    info!("{INNER_NAME}: weave: session ended");

    // This session existing at all means a central connected to us, and that
    // connection consumed the connectable advertisement. Spawned rather than
    // awaited: this future is the body of BlueZ's StartNotify call, and its
    // D-Bus reply shouldn't wait out a disconnect.
    tokio::spawn(cycle_advert_when_peer_gone(adapter, peer));
}

/// Waits for the finished session's peer to drop its LE connection, then asks
/// [`ReceiverAdvertiser`](crate::hdl::ReceiverAdvertiser) for a fresh
/// advertisement. Re-registering while the link is still up is how phantom
/// never-enabled registrations are made, so the wait matters as much as the
/// signal.
pub(crate) async fn cycle_advert_when_peer_gone(adapter: Arc<Adapter>, peer: Option<Address>) {
    // Keep the scanner off the air while the peer finishes up and possibly
    // comes straight back to open the transfer socket -- scan windows were
    // measured stretching this phase's ATT round-trips from ~30ms to ~370ms.
    let _suppress = BleScanSuppressor::new();
    match peer {
        Some(addr) => {
            let deadline = Instant::now() + PEER_GONE_WAIT;
            loop {
                // An Err means BlueZ no longer tracks the device at all.
                let connected = match adapter.device(addr) {
                    Ok(device) => device.is_connected().await.unwrap_or(false),
                    Err(_) => false,
                };
                if !connected {
                    break;
                }
                if Instant::now() >= deadline {
                    debug!(
                        "{INNER_NAME}: peer {addr} still connected after {PEER_GONE_WAIT:?}; cycling the advertisement anyway"
                    );
                    break;
                }
                tokio::time::sleep(PEER_GONE_POLL).await;
            }
        }
        // The session never learnt who connected; give the teardown a moment.
        None => tokio::time::sleep(PEER_GONE_FALLBACK).await,
    }
    request_advert_cycle();
}

/// Thin BlueZ adapter over [`run_weave_session`]: forwards this peer's
/// packets into the transport-generic session and pumps its notifications
/// out through the characteristic notifier. Returns the peer's address once
/// the weave handshake has identified it.
async fn weave_session_adapter(
    mut notifier: CharacteristicNotifier,
    rx: &mut UnboundedReceiver<(Address, Vec<u8>)>,
    ctk: CancellationToken,
    sender: Sender<ChannelMessage>,
    tcp_port: u16,
    local_eid: Option<[u8; 4]>,
) -> Option<Address> {
    let (pkt_tx, pkt_rx) = unbounded_channel::<Vec<u8>>();
    let (notify_tx, mut notify_rx) = unbounded_channel::<Vec<u8>>();
    // No notify-size cap of our own: the weave handshake's selected packet
    // size governs, exactly as before the extraction.
    let mut session = tokio::spawn(run_weave_session(
        pkt_rx,
        notify_tx,
        sender,
        tcp_port,
        local_eid,
        "ble-weave".to_string(),
        usize::MAX,
    ));

    let mut peer: Option<Address> = None;
    loop {
        tokio::select! {
            _ = ctk.cancelled() => {
                debug!("{INNER_NAME}: weave: superseded by a new connection, closing");
                session.abort();
                break;
            }
            _ = tokio::time::sleep(LIVENESS_TICK) => {
                // A phone that walks off, or whose link hits the supervision
                // timeout, sends neither ERROR nor DISCONNECTION. BlueZ still
                // calls StopNotify when the link drops, so watch for that:
                // without it the session would sit here forever holding the
                // weave socket, and every later connection would be left
                // hanging in "Connecting" until the app was restarted.
                if notifier.is_stopped() {
                    debug!("{INNER_NAME}: weave: notifications stopped, closing");
                    session.abort();
                    break;
                }
            }
            maybe_pkt = rx.recv() => {
                let Some((addr, pkt)) = maybe_pkt else {
                    session.abort();
                    break;
                };
                match peer {
                    // The peer is whoever sends the weave connection request;
                    // packets before it are forwarded for the session's
                    // handshake to ignore, exactly as the inline loop did.
                    None => {
                        if !pkt.is_empty()
                            && pkt[0] & WEAVE_CONTROL != 0
                            && pkt[0] & WEAVE_CMD_MASK == WEAVE_CMD_CONN_REQUEST
                        {
                            peer = Some(addr);
                        }
                    }
                    Some(p) if addr != p => {
                        debug!("{INNER_NAME}: weave: ignoring a packet from {addr}, this session is {p}'s");
                        continue;
                    }
                    _ => {}
                }
                if pkt_tx.send(pkt).is_err() {
                    break;
                }
            }
            maybe_notify = notify_rx.recv() => {
                let Some(pkt) = maybe_notify else { break; };
                if let Err(e) = notifier.notify(pkt).await {
                    error!("{INNER_NAME}: weave: notify failed: {e}");
                    session.abort();
                    break;
                }
            }
            _ = &mut session => break,
        }
    }
    peer
}
