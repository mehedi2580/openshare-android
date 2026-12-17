use std::sync::Arc;
use std::time::Duration;

use bluer::l2cap::{Security, SecurityLevel, Socket, SocketAddr, Stream};
use bluer::{Adapter, AddressType};
use tokio::sync::broadcast::Sender;
use tokio_util::sync::CancellationToken;

use crate::channel::ChannelMessage;
use crate::hdl::ble_proto::serve_l2cap_stream;
use crate::hdl::{BleScanSuppressor, cycle_advert_when_peer_gone};

const INNER_NAME: &str = "L2capServer";

// The dialect protocol (commands, intro/ack frames, frame IO) lives in
// `ble_proto`; re-exported here so existing `crate::hdl::...` paths resolve.
pub(crate) use crate::hdl::ble_proto::{
    CMD_REQUEST_DATA_CONNECTION, CMD_RESPONSE_DATA_CONNECTION_READY, SOCKET_CTRL_DISCONNECTION,
    SVC_HASH, build_ack_frame, build_intro_frame, read_frame, send_frame,
};

/// Android caps its L2CAP transmit packets at 1024 bytes; receive room beyond
/// that is free robustness.
const RECV_MTU: u16 = 4096;

/// LE CoC server for the Nearby BLE_L2CAP medium.
///
/// A phone that saw our PSM in the advertisement connects here instead of the
/// GATT socket -- skipping GATT service discovery, which is the slow part of
/// every BLE connect. Two wire dialects exist and the first bytes reveal
/// which one a client speaks:
///
/// * GmsCore opens the mediums *BLE socket* stream directly: u32-BE-length
///   frames whose payload is the same `[service_id_hash][data]` message
///   format the GATT weave socket carries (control frames under an all-zero
///   hash, `[u32 len][OfflineFrame]` entries under the service hash).
/// * The C++ platforms speak the BleL2capPacket command handshake
///   (advertisement request / data-connection request), after which the raw
///   socket becomes the standard endpoint channel.
pub struct L2capServer {
    listener: bluer::l2cap::StreamListener,
    adapter: Arc<Adapter>,
}

impl L2capServer {
    /// Binds an LE CoC server socket on this adapter with a kernel-assigned
    /// dynamic PSM and returns it together with that PSM.
    pub async fn bind() -> Result<(Self, u16), anyhow::Error> {
        let session = bluer::Session::new().await?;
        let adapter = session.default_adapter().await?;

        let socket = Socket::<Stream>::new_stream()?;
        // Android connects with an *insecure* L2CAP channel (no bonding), so
        // requiring encryption here would reject every phone.
        socket.set_security(Security {
            level: SecurityLevel::Low,
            key_size: 0,
        })?;
        socket.set_recv_mtu(RECV_MTU)?;
        socket.bind(SocketAddr::new(
            adapter.address().await?,
            AddressType::LePublic,
            0, // let the kernel pick a dynamic PSM
        ))?;
        let listener = socket.listen(2)?;
        let psm = listener.as_ref().local_addr()?.psm;

        Ok((
            Self {
                listener,
                adapter: Arc::new(adapter),
            },
            psm,
        ))
    }

    pub async fn run(
        self,
        advert: Vec<u8>,
        sender: Sender<ChannelMessage>,
        tcp_port: u16,
        ctk: CancellationToken,
    ) {
        info!("{INNER_NAME}: accepting Quick Share connections");
        loop {
            tokio::select! {
                _ = ctk.cancelled() => {
                    info!("{INNER_NAME}: tracker cancelled, returning");
                    return;
                }
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, peer)) => {
                        info!("{INNER_NAME}: connection from {}", peer.addr);
                        let advert = advert.clone();
                        let sender = sender.clone();
                        let adapter = self.adapter.clone();
                        tokio::spawn(async move {
                            // Scanning steals airtime from the link, exactly
                            // as it does from GATT sessions.
                            let _suppressor = BleScanSuppressor::new();
                            if let Err(e) =
                                serve_connection(stream, &advert, sender, tcp_port).await
                            {
                                debug!("{INNER_NAME}: connection from {} ended: {e}", peer.addr);
                            }
                            // The LE connection carrying this socket consumed
                            // a connectable advertising instance, same as any
                            // other connection.
                            cycle_advert_when_peer_gone(adapter, Some(peer.addr)).await;
                        });
                    }
                    Err(e) => {
                        warn!("{INNER_NAME}: accept failed: {e}");
                        tokio::select! {
                            _ = ctk.cancelled() => return,
                            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                        }
                    }
                },
            }
        }
    }
}

/// Delegates to the transport-generic dialect runner in
/// [`crate::hdl::ble_proto`]; the BlueZ stream is just one byte pipe.
async fn serve_connection(
    stream: Stream,
    advert: &[u8],
    sender: Sender<ChannelMessage>,
    tcp_port: u16,
) -> Result<(), anyhow::Error> {
    serve_l2cap_stream(stream, advert, sender, tcp_port, "ble-l2cap".to_string()).await
}
