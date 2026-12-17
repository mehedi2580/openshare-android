//! Platform-free BLE protocol for the Quick Share receiver: advertisement
//! encode/header (extracted from the Linux `blea` module), the GATT weave
//! session runner (extracted from `gatt`), and the L2CAP CoC dialect runner
//! (extracted from `l2cap`). The Linux BlueZ modules are thin adapters over
//! this code; on Android the Kotlin bridge feeds the same runners from
//! `BluetoothGattServer` / `BluetoothSocket` byte pipes.

use std::time::Duration;

use once_cell::sync::Lazy;
use rand::Rng;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::broadcast::Sender;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::time::Instant;

use super::{InboundRequest, MigratableStream};
use crate::channel::ChannelMessage;
use crate::errors::AppError;

// 3-byte hash of the "NearbySharing" service id (matches the mDNS _FC9F5ED42C8A type).
pub(crate) const SVC_HASH: [u8; 3] = [0xfc, 0x9f, 0x5e];
// endpoint_info identity bytes come from crate::utils::ENDPOINT_IDENTITY so
// the BLE advertisement and the mDNS TXT record present the same identity and
// the phone merges them into one share target.
// Connections advertisement trailer after endpoint_info: bluetooth MAC(6) + extra(2).
//
// The MAC must stay all-zero. It is the `bluetooth_mac_address` field of the
// Nearby Connections advertisement, and a phone that reads a valid-looking
// address there will prefer BR/EDR over BLE and try to open an RFCOMM channel
// to it before anything else. We don't run an RFCOMM listener, so whatever we
// put here is a dead end the phone has to time out on -- once against the
// address that was captured from the Pixel this layout was derived from, and
// once against our own adapter if we advertised that instead. Nearby's own
// encoder writes zeros when Bluetooth isn't available and its parser rejects
// an all-zero address, which is exactly the "skip BR/EDR, go straight to BLE"
// answer we want.
const QS_CONN_MAC_EXTRA: [u8; 8] = [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
// Random per-run device token carried in the mediums advertisement trailer.
static DEVICE_TOKEN: Lazy<[u8; 2]> = Lazy::new(|| {
    let mut token = [0u8; 2];
    rand::rng().fill_bytes(&mut token);
    token
});

/// Build the 0xFEF3 service data advertising this device as a QuickShare
/// receiver endpoint. `endpoint_id` must be the same 4 bytes used by MDnsServer.
pub fn receiver_service_data(
    endpoint_id: [u8; 4],
    device_type: u8,
    device_name: &str,
    l2cap_psm: Option<u16>,
) -> Vec<u8> {
    // Inner Nearby Share application advertisement (== the mDNS "n" TXT record):
    //   1B header: version(3b)=1 | visibility(1b)=0(visible) | device_type(3b) | reserved
    //   16B identity (2B salt + 14B metadata-key hash)
    //   1B name length + UTF-8 name (plaintext, since we're visible to "Everyone")
    let mut einfo: Vec<u8> = Vec::new();
    // Byte-identical to the mDNS TXT "n" record (see gen_mdns_endpoint_info):
    // version 0, visible, same shared identity, same name. Any differing byte
    // makes the phone list the BLE- and mDNS-discovered endpoints as two
    // separate devices.
    einfo.push((device_type & 0x7) << 1);
    einfo.extend_from_slice(crate::utils::ENDPOINT_IDENTITY.as_slice());
    let mut name = device_name.as_bytes().to_vec();
    name.truncate(255);
    einfo.push(name.len() as u8);
    einfo.extend_from_slice(&name);

    // Nearby Connections offline BLE advertisement carrying the endpoint id + info.
    let mut data: Vec<u8> = Vec::new();
    data.push(0x23); // version(3b)=1 | pcp(5b)
    data.extend_from_slice(&SVC_HASH);
    data.extend_from_slice(&endpoint_id);
    data.push(einfo.len() as u8);
    data.extend_from_slice(&einfo);
    data.extend_from_slice(&QS_CONN_MAC_EXTRA);

    // Mediums BLE advertisement wrapper. Trailer: device_token(2), then the
    // extra-fields bitmask -- bit 0 carries our L2CAP PSM so phones connect
    // straight to the CoC socket and skip GATT discovery entirely. (The old
    // build copied the capture's 69 trailing bytes verbatim, which advertised
    // the *Pixel's* PSM and instant-connection blob: phones were being sent
    // to an L2CAP port nobody listened on.)
    let mut sd: Vec<u8> = Vec::new();
    sd.push(0x48); // version(3b)=2 | socket_version(3b)=2 | fast(1b)=0 | reserved
    sd.extend_from_slice(&SVC_HASH);
    sd.extend_from_slice(&(data.len() as u32).to_be_bytes());
    sd.extend_from_slice(&data);
    sd.extend_from_slice(DEVICE_TOKEN.as_slice());
    match l2cap_psm {
        Some(psm) => {
            sd.push(0x01); // extra fields: PSM present
            sd.extend_from_slice(&psm.to_be_bytes());
        }
        None => sd.push(0x00), // extra fields: none
    }
    sd
}

/// Extracts the 4-byte `endpoint_id` embedded by [`receiver_service_data`].
pub fn endpoint_id_from_service_data(sd: &[u8]) -> Option<[u8; 4]> {
    if sd.len() >= 16 && sd[0] == 0x48 && sd[8] == 0x23 {
        sd[12..16].try_into().ok()
    } else {
        None
    }
}

// ----------------------------------------------------------------------------
// Mediums BLE advertisement *header* (Nearby Connections BLE v2).
//
// Our full receiver advertisement is ~121 bytes -- far past the 31-byte legacy
// BLE payload limit, so BlueZ can only emit it as an *extended* advertisement.
// Phones can see an extended advert but connecting into one (chasing the
// AUX_ADV_IND on a secondary channel) is flaky, which is the "Connecting..."
// roulette.
//
// Nearby's actual design for this is the two-tier advertisement: put a tiny
// fixed-size *header* on the air (fits legacy), and serve the full payload from
// a GATT characteristic ("slot 0"). A scanning phone reads the header, checks
// its Bloom filter for a service id it cares about, and if interested connects
// and reads the real advertisement from slot 0 -- the characteristic this GATT
// server already exposes at `00000000-0000-3000-8000-000000000000`.
//
// Layout (see google/nearby ble_advertisement_header.cc), 15 bytes:
//   [1] version(3b)=2 | extended(1b)=0 | num_slots(4b)=1   => 0x41
//   [10] service-id Bloom filter
//   [4] advertisement hash (dedup key only; never verified against slot 0)
// An optional 2-byte PSM may follow; we omit it (PSM 0 => no L2CAP, GATT read).

/// The service id a Nearby Share receiver filters on. Its SHA-256 prefix is the
/// `fc9f5e` service hash used throughout this crate.
const NEARBY_SERVICE_ID: &[u8] = b"NearbySharing";
/// version=kV2(2)<<5 | extended-bit slot | num_slots=1. One GATT advertisement
/// slot; bit 4 says "the full advertisement is also on the air as an extended
/// advertisement", which lets extended-capable phones skip the GATT fetch.
const HEADER_VERSION_BYTE: u8 = (2 << 5) | (1 & 0x0f);
const HEADER_EXTENDED_BIT: u8 = 0x10;
const BLOOM_FILTER_BYTES: usize = 10;
const ADVERTISEMENT_HASH_BYTES: usize = 4;
/// Length of the anonymising random service id the real client mixes in.
const DUMMY_SERVICE_ID_LEN: usize = 128;

/// MurmurHash3 x64_128 (canonical, aappleby/smhasher) -- the hash Nearby's
/// Bloom filter is built on. Only the low 64 bits of the 128-bit result are
/// used, so that is all we return.
fn murmur3_x64_128_low(data: &[u8]) -> u64 {
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;
    let mut h1: u64 = 0;
    let mut h2: u64 = 0;

    let nblocks = data.len() / 16;
    for i in 0..nblocks {
        let b = i * 16;
        let mut k1 = u64::from_le_bytes(data[b..b + 8].try_into().unwrap());
        let mut k2 = u64::from_le_bytes(data[b + 8..b + 16].try_into().unwrap());

        k1 = k1.wrapping_mul(C1);
        k1 = k1.rotate_left(31);
        k1 = k1.wrapping_mul(C2);
        h1 ^= k1;
        h1 = h1.rotate_left(27);
        h1 = h1.wrapping_add(h2);
        h1 = h1.wrapping_mul(5).wrapping_add(0x52dce729);

        k2 = k2.wrapping_mul(C2);
        k2 = k2.rotate_left(33);
        k2 = k2.wrapping_mul(C1);
        h2 ^= k2;
        h2 = h2.rotate_left(31);
        h2 = h2.wrapping_add(h1);
        h2 = h2.wrapping_mul(5).wrapping_add(0x38495ab5);
    }

    // Tail -- mirrors the C switch's fall-through exactly.
    let t = &data[nblocks * 16..];
    let n = t.len();
    let mut k1: u64 = 0;
    let mut k2: u64 = 0;
    if n >= 15 {
        k2 ^= (t[14] as u64) << 48;
    }
    if n >= 14 {
        k2 ^= (t[13] as u64) << 40;
    }
    if n >= 13 {
        k2 ^= (t[12] as u64) << 32;
    }
    if n >= 12 {
        k2 ^= (t[11] as u64) << 24;
    }
    if n >= 11 {
        k2 ^= (t[10] as u64) << 16;
    }
    if n >= 10 {
        k2 ^= (t[9] as u64) << 8;
    }
    if n >= 9 {
        k2 ^= t[8] as u64;
        k2 = k2.wrapping_mul(C2);
        k2 = k2.rotate_left(33);
        k2 = k2.wrapping_mul(C1);
        h2 ^= k2;
    }
    if n >= 8 {
        k1 ^= (t[7] as u64) << 56;
    }
    if n >= 7 {
        k1 ^= (t[6] as u64) << 48;
    }
    if n >= 6 {
        k1 ^= (t[5] as u64) << 40;
    }
    if n >= 5 {
        k1 ^= (t[4] as u64) << 32;
    }
    if n >= 4 {
        k1 ^= (t[3] as u64) << 24;
    }
    if n >= 3 {
        k1 ^= (t[2] as u64) << 16;
    }
    if n >= 2 {
        k1 ^= (t[1] as u64) << 8;
    }
    if n >= 1 {
        k1 ^= t[0] as u64;
        k1 = k1.wrapping_mul(C1);
        k1 = k1.rotate_left(31);
        k1 = k1.wrapping_mul(C2);
        h1 ^= k1;
    }

    let len = data.len() as u64;
    h1 ^= len;
    h2 ^= len;
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    h1 = fmix64(h1);
    h2 = fmix64(h2);
    h1 = h1.wrapping_add(h2);
    // h2 is the high 64 bits; unused.
    h1
}

fn fmix64(mut k: u64) -> u64 {
    k ^= k >> 33;
    k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
    k ^= k >> 33;
    k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    k ^= k >> 33;
    k
}

/// The five bit positions an element sets/tests in an `nbits`-wide Bloom filter,
/// per Nearby's `BloomFilter::GetHashes` (5 reps over the murmur low-64 halves).
fn bloom_positions(element: &[u8], nbits: usize) -> [usize; 5] {
    let low = murmur3_x64_128_low(element);
    let hash1 = (low & 0xffff_ffff) as u32 as i32;
    let hash2 = ((low >> 32) & 0xffff_ffff) as u32 as i32;
    let mut out = [0usize; 5];
    for (idx, slot) in out.iter_mut().enumerate() {
        let i = (idx + 1) as i32;
        let mut combined = hash1.wrapping_add(i.wrapping_mul(hash2));
        // Flip the bits of a negative value to guarantee non-negative, exactly
        // as the C++ does before the `% size` (which then can't go haywire).
        if combined < 0 {
            combined = !combined;
        }
        *slot = (combined as usize) % nbits;
    }
    out
}

/// Builds the 10-byte service-id Bloom filter over the given elements. Bit
/// position p lives at `bytes[p / 8] |= 1 << (p % 8)` (Nearby's serialisation).
fn build_bloom_filter(elements: &[&[u8]]) -> [u8; BLOOM_FILTER_BYTES] {
    let nbits = BLOOM_FILTER_BYTES * 8;
    let mut bytes = [0u8; BLOOM_FILTER_BYTES];
    for element in elements {
        for pos in bloom_positions(element, nbits) {
            bytes[pos / 8] |= 1 << (pos % 8);
        }
    }
    bytes
}

fn sha256_prefix(data: &[u8], n: usize) -> Vec<u8> {
    Sha256::digest(data)[..n].to_vec()
}

/// Nearby's chained advertisement hash: seed with SHA-256 of the dummy service
/// id, then fold in each slot's advertisement. Truncated to 4 bytes. This is
/// only ever used as a cache/dedup key by scanners -- it is never checked
/// against the bytes actually served from slot 0 -- so its exact value doesn't
/// gate discovery; we still compute it faithfully.
fn advertisement_hash(dummy_service_id: &[u8], slots: &[&[u8]]) -> Vec<u8> {
    let mut hash = sha256_prefix(dummy_service_id, ADVERTISEMENT_HASH_BYTES);
    for slot in slots {
        let mut body = Vec::with_capacity(hash.len() + slot.len());
        body.extend_from_slice(&hash);
        body.extend_from_slice(slot);
        hash = sha256_prefix(&body, ADVERTISEMENT_HASH_BYTES);
    }
    hash
}

/// Builds the 15-byte legacy-sized advertisement header that points a scanning
/// phone at the full advertisement served from GATT slot 0 (`full_advert`).
///
/// The Bloom filter must answer "yes" for `PossiblyContains("NearbySharing")`
/// on the phone, or it discards us as uninteresting before ever reading slot 0;
/// the random dummy service id only anonymises the filter and never has to be
/// recovered. Computed once and kept stable for the lifetime of the advertiser
/// so the header's hash stays a consistent dedup key.
pub fn build_advertisement_header(
    full_advert: &[u8],
    extended_on_air: bool,
    l2cap_psm: Option<u16>,
) -> Vec<u8> {
    let mut dummy = [0u8; DUMMY_SERVICE_ID_LEN];
    rand::rng().fill_bytes(&mut dummy);

    let bloom = build_bloom_filter(&[&dummy, NEARBY_SERVICE_ID]);
    let hash = advertisement_hash(&dummy, &[full_advert]);

    let mut header = Vec::with_capacity(1 + BLOOM_FILTER_BYTES + ADVERTISEMENT_HASH_BYTES);
    let mut version_byte = HEADER_VERSION_BYTE;
    if extended_on_air {
        version_byte |= HEADER_EXTENDED_BIT;
    }
    header.push(version_byte);
    header.extend_from_slice(&bloom);
    header.extend_from_slice(&hash);
    if let Some(psm) = l2cap_psm {
        header.extend_from_slice(&psm.to_be_bytes());
    }
    header
}

/// The same advertisement header with its "an extended copy is on the air"
/// bit cleared: what to advertise when the extended instance couldn't be
/// registered. The Bloom filter and hash are untouched, so it stays the same
/// dedup key.
pub fn header_without_extended_bit(header: &[u8]) -> Vec<u8> {
    let mut header = header.to_vec();
    if let Some(version_byte) = header.first_mut() {
        *version_byte &= !HEADER_EXTENDED_BIT;
    }
    header
}

// ----------------------------------------------------------------------------
// GATT weave session (transport-generic).
//
// The phone writes weave packets to the ToPeripheral characteristic and reads
// ours as notifications on FromPeripheral. Here that is just two packet
// channels: `rx` carries whole weave packets from the peer, `notify` carries
// whole weave packets to it. The Linux GATT server and the Android bridge
// both adapt their radio callbacks onto these channels.

const WEAVE_INNER_NAME: &str = "ReceiverGattServer";

// Weave packet header bits (internal/weave/packet.cc).
pub(crate) const WEAVE_CONTROL: u8 = 0b1000_0000;
pub(crate) const WEAVE_CMD_MASK: u8 = 0b0000_1111;
const WEAVE_FIRST_BIT: u8 = 0b0000_1000;
const WEAVE_LAST_BIT: u8 = 0b0000_0100;
const WEAVE_COUNTER_MASK: u8 = 0b0111_0000;
pub(crate) const WEAVE_CMD_CONN_REQUEST: u8 = 0;
const WEAVE_CMD_CONN_CONFIRM: u8 = 1;
const WEAVE_CMD_ERROR: u8 = 2;
const WEAVE_PROTOCOL_VERSION: u16 = 1;

/// How long to wait for the phone's weave connection request once it has
/// enabled notifications.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// How often an otherwise idle session checks that the link is still up.
pub(crate) const LIVENESS_TICK: Duration = Duration::from_secs(2);
/// Backstop for a link that goes quiet without the platform noticing.
/// Generous, because a session with no bandwidth upgrade stays open and idle
/// while the user decides whether to accept the transfer.
const IDLE_LIMIT: Duration = Duration::from_secs(120);

/// Bridges the weave BLE socket to the (transport-generic) inbound handshake:
/// answers the Connection Request, then shuttles the `[hash][len][OfflineFrame]`
/// stream between the phone and an `InboundRequest` running over an in-memory
/// duplex. `max_notify_payload` caps the weave packet payload we emit (the
/// ATT MTU minus headers on Android; `usize::MAX` lets the handshake's
/// selected size govern alone, as on Linux).
pub async fn run_weave_session(
    mut rx: UnboundedReceiver<Vec<u8>>,
    notify: UnboundedSender<Vec<u8>>,
    sender: Sender<ChannelMessage>,
    tcp_port: u16,
    local_eid: Option<[u8; 4]>,
    session_id: String,
    max_notify_payload: usize,
) {
    info!("{WEAVE_INNER_NAME}: weave: notify session open");

    // 1. Weave connection handshake.
    let handshake_deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let selected = loop {
        tokio::select! {
            _ = tokio::time::sleep_until(handshake_deadline) => {
                debug!("{WEAVE_INNER_NAME}: weave: no connection request within {HANDSHAKE_TIMEOUT:?}, closing");
                return;
            }
            maybe_pkt = rx.recv() => match maybe_pkt {
                Some(pkt)
                    if !pkt.is_empty()
                        && pkt[0] & WEAVE_CONTROL != 0
                        && pkt[0] & WEAVE_CMD_MASK == WEAVE_CMD_CONN_REQUEST =>
                {
                    let max = if pkt.len() >= 7 {
                        u16::from_be_bytes([pkt[5], pkt[6]])
                    } else {
                        100
                    };
                    break max.min(509).max(20);
                }
                Some(_) => continue,
                None => return,
            },
        }
    };
    let confirm = vec![
        WEAVE_CONTROL | WEAVE_CMD_CONN_CONFIRM,
        (WEAVE_PROTOCOL_VERSION >> 8) as u8,
        (WEAVE_PROTOCOL_VERSION & 0xff) as u8,
        (selected >> 8) as u8,
        (selected & 0xff) as u8,
    ];
    if notify.send(confirm).is_err() {
        error!("{WEAVE_INNER_NAME}: weave: conn-confirm failed: notify channel closed");
        return;
    }
    let max_payload = ((selected as usize).saturating_sub(1))
        .min(max_notify_payload)
        .max(1);
    info!("{WEAVE_INNER_NAME}: weave: connected (selected={selected}, max_payload={max_payload})");

    // Introduce ourselves on the BLE socket layer. Google's BleSocket sends an
    // INTRODUCTION control message from both sides at socket start, and the
    // phone stalls ~4 seconds at the head of every session waiting for ours.
    // Single weave data packet: counter 1, first+last set.
    {
        let intro_msg: &[u8] = &[
            0, 0, 0, // control service-id hash slot
            0x08, 0x01, // SocketControlFrame.type = INTRODUCTION
            0x12, 0x07, // introduction submessage, 7 bytes
            0x0a, 0x03, 0xfc, 0x9f, 0x5e, // service id hash
            0x10, 0x02, // socket version 2
        ];
        let mut wp = Vec::with_capacity(1 + intro_msg.len());
        wp.push(((1u8 & 0x07) << 4) | WEAVE_FIRST_BIT | WEAVE_LAST_BIT);
        wp.extend_from_slice(intro_msg);
        if notify.send(wp).is_err() {
            error!("{WEAVE_INNER_NAME}: weave: introduction failed: notify channel closed");
            return;
        }
    }

    // 2. Run the inbound handshake over an in-memory duplex; we bridge the bytes.
    //
    // Not aborted when this session ends: by then the payload has usually moved
    // to TCP via the bandwidth upgrade, and the duplex closing is what tells a
    // handshake that hasn't upgraded to give up.
    let (inbound_side, weave_side) = tokio::io::duplex(64 * 1024);
    let (mut weave_rd, mut weave_wr) = tokio::io::split(weave_side);
    let isender = sender.clone();
    tokio::spawn(async move {
        let mut ir = InboundRequest::new(
            MigratableStream::Ble(inbound_side),
            session_id,
            isender,
        );
        ir.set_bwu_tcp_port(tcp_port);
        if let Some(eid) = local_eid {
            ir.set_local_endpoint_id(eid);
        }
        loop {
            if let Err(e) = ir.handle().await {
                if !matches!(e.downcast_ref(), Some(AppError::NotAnError)) {
                    debug!("{WEAVE_INNER_NAME}: weave inbound ended: {e}");
                }
                break;
            }
            // Once the encrypted connection is up, upgrade the payload to Wi-Fi.
            if ir.take_bwu_pending() || ir.bwu_retry_due() {
                if let Err(e) = ir.do_bwu().await {
                    warn!("{WEAVE_INNER_NAME}: BWU failed, staying on BLE: {e}");
                }
            }
        }
    });

    // 3. Shuttle loop.
    let mut reasm: Vec<u8> = Vec::new(); // reassembles fragmented weave messages
    let mut out_buf: Vec<u8> = Vec::new(); // accumulates inbound's [len][frame] writes
    let mut send_counter: u8 = 2; // conn-confirm was 0, our introduction 1
    let mut rbuf = [0u8; 2048];
    let mut last_activity = Instant::now();

    loop {
        tokio::select! {
            _ = tokio::time::sleep(LIVENESS_TICK) => {
                if last_activity.elapsed() >= IDLE_LIMIT {
                    debug!("{WEAVE_INNER_NAME}: weave: idle for {IDLE_LIMIT:?}, closing");
                    break;
                }
            }
            maybe_pkt = rx.recv() => {
                let Some(pkt) = maybe_pkt else { break; };
                last_activity = Instant::now();
                if pkt.is_empty() { continue; }
                let hdr = pkt[0];
                debug!("{WEAVE_INNER_NAME}: rx pkt hdr={hdr:#04x} plen={}", pkt.len());
                if hdr & WEAVE_CONTROL != 0 {
                    if hdr & WEAVE_CMD_MASK == WEAVE_CMD_ERROR {
                        debug!("{WEAVE_INNER_NAME}: weave: peer sent ERROR, closing");
                        break;
                    }
                    continue;
                }
                // Data weave packet: reassemble first..last into a message.
                reasm.extend_from_slice(&pkt[1..]);
                if hdr & WEAVE_LAST_BIT == 0 {
                    continue;
                }
                let msg = std::mem::take(&mut reasm);
                if msg.len() < 3 {
                    continue;
                }
                debug!("{WEAVE_INNER_NAME}: rx msg {} bytes: {}", msg.len(), hex::encode(&msg[..msg.len().min(24)]));
                if msg[0..3] == [0, 0, 0] {
                    // BLE control packet (SocketControlFrame): 00 00 00 08 <type> ...
                    let ctrl_type = if msg.len() >= 5 && msg[3] == 0x08 { msg[4] } else { 0 };
                    match ctrl_type {
                        SOCKET_CTRL_INTRODUCTION => debug!("{WEAVE_INNER_NAME}: weave: INTRODUCTION"),
                        SOCKET_CTRL_DISCONNECTION => {
                            debug!("{WEAVE_INNER_NAME}: weave: DISCONNECTION");
                            break;
                        }
                        _ => debug!("{WEAVE_INNER_NAME}: weave: control {}", hex::encode(&msg)),
                    }
                    continue;
                }
                // Data packet: strip 3-byte hash, forward [len][frame] to inbound.
                let inner = &msg[3..];
                let len_field = if inner.len() >= 4 {
                    u32::from_be_bytes([inner[0], inner[1], inner[2], inner[3]])
                } else {
                    0
                };
                debug!(
                    "{WEAVE_INNER_NAME}: -> inbound {} bytes, len_field={len_field} hash={}",
                    inner.len(),
                    hex::encode(&msg[..3])
                );
                if weave_wr.write_all(inner).await.is_err() {
                    break;
                }
            }
            r = weave_rd.read(&mut rbuf) => {
                match r {
                    Ok(0) => break, // inbound closed
                    Ok(n) => {
                        last_activity = Instant::now();
                        out_buf.extend_from_slice(&rbuf[..n]);
                        // Emit each complete [len(4)][frame] as a BLE data message.
                        loop {
                            if out_buf.len() < 4 { break; }
                            let len = u32::from_be_bytes([out_buf[0], out_buf[1], out_buf[2], out_buf[3]]) as usize;
                            if out_buf.len() < 4 + len { break; }
                            let entry: Vec<u8> = out_buf.drain(0..4 + len).collect();
                            let mut message = Vec::with_capacity(3 + entry.len());
                            message.extend_from_slice(&SVC_HASH);
                            message.extend_from_slice(&entry);
                            // Fragment into weave data packets.
                            let total = message.len();
                            let mut off = 0;
                            while off < total {
                                let end = (off + max_payload).min(total);
                                let first = off == 0;
                                let last = end == total;
                                let mut wp = Vec::with_capacity(1 + (end - off));
                                let mut h = (send_counter & 0x07) << 4;
                                if first { h |= WEAVE_FIRST_BIT; }
                                if last { h |= WEAVE_LAST_BIT; }
                                let _ = WEAVE_COUNTER_MASK; // documents counter field
                                wp.push(h);
                                wp.extend_from_slice(&message[off..end]);
                                send_counter = send_counter.wrapping_add(1);
                                if notify.send(wp).is_err() {
                                    error!("{WEAVE_INNER_NAME}: weave: notify failed: channel closed");
                                    return;
                                }
                                off = end;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }
}

// BleL2capPacket commands (google/nearby ble_l2cap_packet.h). Requests 1 and
// 21 are followed by [u16 BE length][payload]; the rest are a bare command
// byte. Spoken by the C++ platforms; GmsCore skips this handshake entirely.
const CMD_REQUEST_ADVERTISEMENT: u8 = 1;
const CMD_REQUEST_ADVERTISEMENT_FINISH: u8 = 2;
pub(crate) const CMD_REQUEST_DATA_CONNECTION: u8 = 3;
const CMD_RESPONSE_ADVERTISEMENT: u8 = 21;
const CMD_RESPONSE_SERVICE_ID_NOT_FOUND: u8 = 22;
pub(crate) const CMD_RESPONSE_DATA_CONNECTION_READY: u8 = 23;

// BLE-socket control frame types (same as the GATT weave socket's).
pub(crate) const SOCKET_CTRL_INTRODUCTION: u8 = 1;
pub(crate) const SOCKET_CTRL_DISCONNECTION: u8 = 2;
const SOCKET_CTRL_PACKET_ACK: u8 = 3;

/// Builds a `[u32 len][00 00 00][SocketControlFrame]` acknowledgement for
/// `acked` received payload bytes. The BLE-socket protocol flow-controls on
/// these: a sender stalls once too many of its bytes go unacknowledged, so a
/// receiver that never acks (us, until now) starves the handshake mid-way.
/// Byte-for-byte the frame the phone itself sends:
/// `08 03` type=PACKET_ACK, `22 len` ack submessage, `0a 03 fc9f5e` service
/// id hash, `10 <varint>` received size.
/// Builds our `[u32 len][00 00 00][SocketControlFrame]` INTRODUCTION.
/// Google's own BleSocket sends one from both sides at socket start, and the
/// phone stalls ~4 seconds waiting for the peer's before proceeding without
/// it -- a pause visible at the head of every session until now.
/// `08 01` type=INTRODUCTION, `12 len` introduction submessage,
/// `0a 03 fc9f5e` service id hash, `10 02` socket version 2.
pub(crate) fn build_intro_frame() -> Vec<u8> {
    let mut msg = vec![
        0u8,
        0,
        0,
        0x08,
        SOCKET_CTRL_INTRODUCTION,
        0x12,
        0x07,
        0x0a,
        0x03,
    ];
    msg.extend_from_slice(&SVC_HASH);
    msg.extend_from_slice(&[0x10, 0x02]);
    let mut frame = Vec::with_capacity(4 + msg.len());
    frame.extend_from_slice(&(msg.len() as u32).to_be_bytes());
    frame.extend_from_slice(&msg);
    frame
}

pub(crate) fn build_ack_frame(acked: usize) -> Vec<u8> {
    let mut varint = Vec::new();
    let mut v = acked as u64;
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            varint.push(byte | 0x80);
        } else {
            varint.push(byte);
            break;
        }
    }
    let sub_len = 5 + 1 + varint.len();
    let mut msg = vec![
        0u8,
        0,
        0,
        0x08,
        SOCKET_CTRL_PACKET_ACK,
        0x22,
        sub_len as u8,
        0x0a,
        0x03,
    ];
    msg.extend_from_slice(&SVC_HASH);
    msg.push(0x10);
    msg.extend_from_slice(&varint);
    let mut frame = Vec::with_capacity(4 + msg.len());
    frame.extend_from_slice(&(msg.len() as u32).to_be_bytes());
    frame.extend_from_slice(&msg);
    frame
}

// ----------------------------------------------------------------------------
// L2CAP CoC session (transport-generic).
//
// A phone that saw our PSM in the advertisement connects here instead of the
// GATT socket -- skipping GATT service discovery, which is the slow part of
// every BLE connect. Two wire dialects exist and the first bytes reveal
// which one a client speaks:
//
// * GmsCore opens the mediums *BLE socket* stream directly: u32-BE-length
//   frames whose payload is the same `[service_id_hash][data]` message
//   format the GATT weave socket carries (control frames under an all-zero
//   hash, `[u32 len][OfflineFrame]` entries under the service hash).
// * The C++ platforms speak the BleL2capPacket command handshake
//   (advertisement request / data-connection request), after which the raw
//   socket becomes the standard endpoint channel.
//
// The stream is any byte pipe: a BlueZ CoC stream on Linux, a duplex fed by
// Kotlin's `BluetoothSocket` pump on Android.

const L2CAP_INNER_NAME: &str = "L2capServer";

/// Reads into `buf`, draining `leftover` before touching the socket.
async fn read_exact_lo<S: AsyncRead + Unpin>(
    stream: &mut S,
    leftover: &mut Vec<u8>,
    buf: &mut [u8],
) -> Result<(), anyhow::Error> {
    let from_leftover = leftover.len().min(buf.len());
    if from_leftover > 0 {
        buf[..from_leftover].copy_from_slice(&leftover[..from_leftover]);
        leftover.drain(..from_leftover);
    }
    if from_leftover < buf.len() {
        stream.read_exact(&mut buf[from_leftover..]).await?;
    }
    Ok(())
}

/// Serves one L2CAP CoC connection: sniffs the dialect from the first four
/// bytes (see the section docs) and bridges it to the inbound handshake
/// under `session_id` (the transfer id consent/cancel messages carry).
pub async fn serve_l2cap_stream<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut stream: S,
    advert: &[u8],
    sender: Sender<ChannelMessage>,
    tcp_port: u16,
    session_id: String,
) -> Result<(), anyhow::Error> {
    // Sniff the dialect from the first four bytes (see the section docs).
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await?; // clean EOF ends the connection
    debug!("{L2CAP_INNER_NAME}: first bytes {}", hex::encode(head));
    let leftover = head.to_vec();

    if head[0] == 0x00 && head[1] == 0x00 {
        // u32-BE frame lengths: the GmsCore BLE-socket stream.
        debug!("{L2CAP_INNER_NAME}: client speaks u32-framed packets");
        serve_ble_socket(stream, leftover, advert, sender, tcp_port, session_id).await
    } else if head[0] == 0x00 {
        // u16-BE packet lengths around the command protocol.
        debug!("{L2CAP_INNER_NAME}: client speaks length-prefixed command packets");
        serve_commands(stream, leftover, true, advert, sender, tcp_port, session_id).await
    } else {
        debug!("{L2CAP_INNER_NAME}: client speaks bare command packets");
        serve_commands(stream, leftover, false, advert, sender, tcp_port, session_id).await
    }
}

/// The GmsCore dialect: u32-BE-length frames. The first frame reveals the
/// sub-dialect: a tiny frame whose payload is a BleL2capPacket command means
/// the command handshake (framed, unlike the C++ bare version) -- after the
/// data-connection request is acknowledged the socket carries the standard
/// `[u32 len][OfflineFrame]` endpoint channel, which the inbound handler
/// reads natively. A frame starting with a 3-byte service-hash slot instead
/// carries weave-style messages, bridged like the GATT socket.
async fn serve_ble_socket<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut stream: S,
    mut leftover: Vec<u8>,
    advert: &[u8],
    sender: Sender<ChannelMessage>,
    tcp_port: u16,
    session_id: String,
) -> Result<(), anyhow::Error> {
    loop {
        let Some(msg) = read_frame(&mut stream, &mut leftover).await? else {
            return Ok(());
        };
        debug!(
            "{L2CAP_INNER_NAME}: rx frame {}",
            hex::encode(&msg[..msg.len().min(24)])
        );

        // Weave-style messages: [00 00 00|service_hash][data].
        if msg.len() >= 3 && (msg[..3] == [0, 0, 0] || msg[..3] == SVC_HASH) {
            let local_eid = endpoint_id_from_service_data(advert);
            return serve_weave_messages(
                stream,
                leftover,
                Some(msg),
                sender,
                tcp_port,
                local_eid,
                session_id,
            )
            .await;
        }

        // Otherwise: a u32-framed BleL2capPacket command.
        match msg.first().copied() {
            Some(CMD_REQUEST_ADVERTISEMENT) => {
                let hash = msg.get(3..).unwrap_or_default();
                if hash.get(..3) == Some(&SVC_HASH[..]) {
                    debug!(
                        "{L2CAP_INNER_NAME}: advertisement requested; sending {} bytes",
                        advert.len()
                    );
                    let mut packet = Vec::with_capacity(3 + advert.len());
                    packet.push(CMD_RESPONSE_ADVERTISEMENT);
                    packet.extend_from_slice(&(advert.len() as u16).to_be_bytes());
                    packet.extend_from_slice(advert);
                    send_frame(&mut stream, &packet).await?;
                } else {
                    debug!(
                        "{L2CAP_INNER_NAME}: advertisement requested for unknown service {}",
                        hex::encode(hash)
                    );
                    send_frame(&mut stream, &[CMD_RESPONSE_SERVICE_ID_NOT_FOUND]).await?;
                }
            }
            Some(CMD_REQUEST_ADVERTISEMENT_FINISH) => {
                debug!("{L2CAP_INNER_NAME}: advertisement fetch finished");
            }
            Some(CMD_REQUEST_DATA_CONNECTION) => {
                info!("{L2CAP_INNER_NAME}: data connection requested; bridging to inbound");
                send_frame(&mut stream, &[CMD_RESPONSE_DATA_CONNECTION_READY]).await?;
                // The data phase keeps the same u32 framing, carrying the
                // weave-style messages (INTRODUCTION control frame first, then
                // service-hash-tagged entries) -- not the bare endpoint
                // channel.
                let local_eid = endpoint_id_from_service_data(advert);
                return serve_weave_messages(
                    stream,
                    leftover,
                    None,
                    sender,
                    tcp_port,
                    local_eid,
                    session_id,
                )
                .await;
            }
            other => anyhow::bail!("unsupported framed command {other:?}"),
        }
    }
}

/// Sends one `[u32 BE length][packet]` frame.
pub(crate) async fn send_frame<S: AsyncWrite + Unpin>(
    stream: &mut S,
    packet: &[u8],
) -> Result<(), anyhow::Error> {
    let mut framed = Vec::with_capacity(4 + packet.len());
    framed.extend_from_slice(&(packet.len() as u32).to_be_bytes());
    framed.extend_from_slice(packet);
    stream.write_all(&framed).await?;
    Ok(())
}

/// Weave-style messages over u32 frames, bridged to the inbound handshake
/// through an in-memory duplex exactly like the GATT weave socket.
async fn serve_weave_messages<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut stream: S,
    mut leftover: Vec<u8>,
    first_msg: Option<Vec<u8>>,
    sender: Sender<ChannelMessage>,
    tcp_port: u16,
    local_eid: Option<[u8; 4]>,
    session_id: String,
) -> Result<(), anyhow::Error> {
    let (inbound_side, local) = tokio::io::duplex(64 * 1024);
    let (mut local_rd, mut local_wr) = tokio::io::split(local);
    tokio::spawn(run_inbound(
        MigratableStream::Ble(inbound_side),
        sender,
        tcp_port,
        local_eid,
        session_id,
    ));

    // Introduce ourselves right away; the phone waits ~4s for this.
    stream.write_all(&build_intro_frame()).await?;

    let mut out_buf: Vec<u8> = Vec::new();
    let mut rbuf = [0u8; 2048];
    let mut pending_msg = first_msg;

    loop {
        // Process a message from the phone (the first one arrives pre-read).
        if let Some(msg) = pending_msg.take() {
            if msg.len() < 3 {
                continue;
            }
            if msg[..3] == [0, 0, 0] {
                let ctrl = if msg.len() >= 5 && msg[3] == 0x08 {
                    msg[4]
                } else {
                    0
                };
                match ctrl {
                    SOCKET_CTRL_INTRODUCTION => debug!("{L2CAP_INNER_NAME}: INTRODUCTION"),
                    SOCKET_CTRL_DISCONNECTION => {
                        debug!("{L2CAP_INNER_NAME}: DISCONNECTION");
                        break;
                    }
                    _ => debug!("{L2CAP_INNER_NAME}: control {}", hex::encode(&msg)),
                }
            } else if msg[..3] == SVC_HASH {
                // The payload is the [u32 len][OfflineFrame] entry the
                // inbound handler reads natively.
                if local_wr.write_all(&msg[3..]).await.is_err() {
                    break;
                }
                // Acknowledge the received bytes or the phone's sender stalls.
                stream.write_all(&build_ack_frame(msg.len() - 3)).await?;
            } else {
                debug!(
                    "{L2CAP_INNER_NAME}: frame for foreign service {}",
                    hex::encode(&msg[..3])
                );
            }
            continue;
        }

        tokio::select! {
            frame = read_frame(&mut stream, &mut leftover) => {
                match frame? {
                    Some(msg) => pending_msg = Some(msg),
                    None => break,
                }
            }
            r = local_rd.read(&mut rbuf) => {
                match r {
                    Ok(0) => break,
                    Ok(n) => {
                        out_buf.extend_from_slice(&rbuf[..n]);
                        loop {
                            if out_buf.len() < 4 { break; }
                            let len = u32::from_be_bytes(out_buf[..4].try_into().unwrap()) as usize;
                            if out_buf.len() < 4 + len { break; }
                            let entry: Vec<u8> = out_buf.drain(0..4 + len).collect();
                            let mut frame = Vec::with_capacity(4 + 3 + entry.len());
                            frame.extend_from_slice(&((3 + entry.len()) as u32).to_be_bytes());
                            frame.extend_from_slice(&SVC_HASH);
                            frame.extend_from_slice(&entry);
                            stream.write_all(&frame).await?;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }
    info!("{L2CAP_INNER_NAME}: BLE-socket session ended");
    Ok(())
}

/// Reads one `[u32 BE length][payload]` frame; `Ok(None)` on clean EOF.
pub(crate) async fn read_frame<S: AsyncRead + Unpin>(
    stream: &mut S,
    leftover: &mut Vec<u8>,
) -> Result<Option<Vec<u8>>, anyhow::Error> {
    let mut len_bytes = [0u8; 4];
    if leftover.is_empty() {
        // Distinguish clean EOF from a mid-frame error.
        match stream.read_exact(&mut len_bytes).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    } else {
        read_exact_lo(stream, leftover, &mut len_bytes).await?;
    }
    let len = u32::from_be_bytes(len_bytes) as usize;
    if len == 0 || len > 1 << 20 {
        anyhow::bail!("implausible frame length {len}");
    }
    let mut msg = vec![0u8; len];
    read_exact_lo(stream, leftover, &mut msg).await?;
    Ok(Some(msg))
}

/// The C++ dialect: BleL2capPacket commands, bare or u16-length-prefixed.
async fn serve_commands<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut stream: S,
    mut leftover: Vec<u8>,
    length_prefixed: bool,
    advert: &[u8],
    sender: Sender<ChannelMessage>,
    tcp_port: u16,
    session_id: String,
) -> Result<(), anyhow::Error> {
    loop {
        let packet: Vec<u8> = if length_prefixed {
            let mut len_bytes = [0u8; 2];
            read_exact_lo(&mut stream, &mut leftover, &mut len_bytes).await?;
            let len = u16::from_be_bytes(len_bytes) as usize;
            if len == 0 || len > 512 {
                anyhow::bail!("implausible packet length {len}");
            }
            let mut buf = vec![0u8; len];
            read_exact_lo(&mut stream, &mut leftover, &mut buf).await?;
            buf
        } else {
            let mut cmd = [0u8; 1];
            read_exact_lo(&mut stream, &mut leftover, &mut cmd).await?;
            let mut packet = vec![cmd[0]];
            if cmd[0] == CMD_REQUEST_ADVERTISEMENT || cmd[0] == CMD_RESPONSE_ADVERTISEMENT {
                let mut len_bytes = [0u8; 2];
                read_exact_lo(&mut stream, &mut leftover, &mut len_bytes).await?;
                let len = u16::from_be_bytes(len_bytes) as usize;
                if len == 0 || len > 512 {
                    anyhow::bail!("implausible payload length {len}");
                }
                packet.extend_from_slice(&len_bytes);
                let start = packet.len();
                packet.resize(start + len, 0);
                read_exact_lo(&mut stream, &mut leftover, &mut packet[start..]).await?;
            }
            packet
        };
        debug!(
            "{L2CAP_INNER_NAME}: rx packet {}",
            hex::encode(&packet[..packet.len().min(24)])
        );

        match packet[0] {
            CMD_REQUEST_ADVERTISEMENT => {
                let hash = packet.get(3..).unwrap_or_default();
                if hash.get(..3) == Some(&SVC_HASH[..]) {
                    debug!(
                        "{L2CAP_INNER_NAME}: advertisement requested; sending {} bytes",
                        advert.len()
                    );
                    let mut resp = Vec::with_capacity(3 + advert.len());
                    resp.push(CMD_RESPONSE_ADVERTISEMENT);
                    resp.extend_from_slice(&(advert.len() as u16).to_be_bytes());
                    resp.extend_from_slice(advert);
                    send_packet(&mut stream, length_prefixed, &resp).await?;
                } else {
                    debug!(
                        "{L2CAP_INNER_NAME}: advertisement requested for unknown service {}",
                        hex::encode(hash)
                    );
                    send_packet(
                        &mut stream,
                        length_prefixed,
                        &[CMD_RESPONSE_SERVICE_ID_NOT_FOUND],
                    )
                    .await?;
                }
            }
            CMD_REQUEST_ADVERTISEMENT_FINISH => {
                debug!("{L2CAP_INNER_NAME}: advertisement fetch finished");
            }
            CMD_REQUEST_DATA_CONNECTION => {
                info!("{L2CAP_INNER_NAME}: data connection requested; bridging to inbound");
                send_packet(
                    &mut stream,
                    length_prefixed,
                    &[CMD_RESPONSE_DATA_CONNECTION_READY],
                )
                .await?;
                if !leftover.is_empty() {
                    anyhow::bail!(
                        "unexpected {} buffered bytes at data-connection start",
                        leftover.len()
                    );
                }
                // The data phase is the bare endpoint channel. Upstream handed
                // the raw socket to the inbound handler; here it is pumped
                // through a duplex so the runner stays transport-generic (the
                // inbound side is the same MigratableStream::Ble the weave
                // paths use, and BWU can still swap it to TCP).
                let (inbound_side, mut local) = tokio::io::duplex(64 * 1024);
                let local_eid = endpoint_id_from_service_data(advert);
                let inbound = tokio::spawn(run_inbound(
                    MigratableStream::Ble(inbound_side),
                    sender,
                    tcp_port,
                    local_eid,
                    session_id,
                ));
                let _ = tokio::io::copy_bidirectional(&mut stream, &mut local).await;
                let _ = inbound.await;
                return Ok(());
            }
            other => anyhow::bail!("unsupported command {other}"),
        }
    }
}

async fn send_packet<S: AsyncWrite + Unpin>(
    stream: &mut S,
    length_prefixed: bool,
    packet: &[u8],
) -> Result<(), anyhow::Error> {
    if length_prefixed {
        let mut framed = Vec::with_capacity(2 + packet.len());
        framed.extend_from_slice(&(packet.len() as u16).to_be_bytes());
        framed.extend_from_slice(packet);
        stream.write_all(&framed).await?;
    } else {
        stream.write_all(packet).await?;
    }
    Ok(())
}

/// Runs the transport-generic inbound handshake; the Wi-Fi bandwidth upgrade
/// works the same as from the GATT weave path.
async fn run_inbound(
    socket: MigratableStream,
    sender: Sender<ChannelMessage>,
    tcp_port: u16,
    local_eid: Option<[u8; 4]>,
    session_id: String,
) {
    let mut ir = InboundRequest::new(socket, session_id, sender);
    ir.set_bwu_tcp_port(tcp_port);
    if let Some(eid) = local_eid {
        ir.set_local_endpoint_id(eid);
    }
    loop {
        if let Err(e) = ir.handle().await {
            if !matches!(e.downcast_ref(), Some(AppError::NotAnError)) {
                debug!("{L2CAP_INNER_NAME}: inbound ended: {e}");
            }
            break;
        }
        if ir.take_bwu_pending() || ir.bwu_retry_due() {
            if let Err(e) = ir.do_bwu().await {
                warn!("{L2CAP_INNER_NAME}: BWU failed, staying on L2CAP: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Golden vectors produced by compiling the canonical smhasher
    // MurmurHash3_x64_128 together with Nearby's exact GetHashes/BloomFilter
    // (see the C++ oracle used while writing this) and printing the results.

    #[test]
    fn murmur3_low64_matches_reference() {
        assert_eq!(murmur3_x64_128_low(b""), 0x0000_0000_0000_0000);
        assert_eq!(murmur3_x64_128_low(b"NearbySharing"), 0x7985_79c2_52d5_fe64);
        assert_eq!(murmur3_x64_128_low(b"ELEMENT_1"), 0x519f_d3f0_18f6_5142);
    }

    #[test]
    fn bloom_filter_matches_reference() {
        // 10-byte (80-bit) filter, one element at a time.
        assert_eq!(
            build_bloom_filter(&[b"NearbySharing"]),
            [0x20, 0x00, 0x00, 0x10, 0x02, 0x00, 0x00, 0x03, 0x00, 0x00]
        );
        assert_eq!(
            build_bloom_filter(&[b"ELEMENT_1"]),
            [0x00, 0x00, 0x04, 0x20, 0x04, 0x00, 0x04, 0x20, 0x00, 0x00]
        );
        // Fixed 16-byte dummy (0x00..0x0f) mixed with the service id.
        let dummy: Vec<u8> = (0u8..16).collect();
        assert_eq!(
            build_bloom_filter(&[&dummy, b"NearbySharing"]),
            [0x60, 0x04, 0x00, 0x10, 0x02, 0x04, 0x00, 0x8b, 0x00, 0x00]
        );
    }

    #[test]
    fn a_real_receiver_bloom_contains_the_service_id() {
        // Whatever random dummy is mixed in, the header the phone reads must
        // still test positive for "NearbySharing", or it never reads slot 0.
        let full = receiver_service_data([1, 2, 3, 4], 2, "Test PC", None);
        for _ in 0..64 {
            let header = build_advertisement_header(&full, false, None);
            assert_eq!(header.len(), 15);
            assert_eq!(header[0], 0x41); // v2, not-extended, 1 slot

            let bloom: [u8; BLOOM_FILTER_BYTES] = header[1..11].try_into().unwrap();
            // Recompute the phone's PossiblyContains("NearbySharing").
            let nbits = BLOOM_FILTER_BYTES * 8;
            let contained = bloom_positions(NEARBY_SERVICE_ID, nbits)
                .iter()
                .all(|&p| bloom[p / 8] & (1 << (p % 8)) != 0);
            assert!(
                contained,
                "bloom filter dropped the service id: {bloom:02x?}"
            );
        }
    }

    #[test]
    fn header_version_byte_is_v2_one_slot() {
        assert_eq!(HEADER_VERSION_BYTE, 0x41);
        let full = receiver_service_data([1, 2, 3, 4], 2, "Test PC", None);
        // With the twin extended instance on the air, the header says so.
        assert_eq!(build_advertisement_header(&full, true, None)[0], 0x51);
        // With a PSM the header grows to its 17-byte form, PSM big-endian.
        let with_psm = build_advertisement_header(&full, true, Some(0x0083));
        assert_eq!(with_psm.len(), 17);
        assert_eq!(&with_psm[15..], &[0x00, 0x83]);
    }

    #[test]
    fn fallback_header_only_clears_the_extended_bit() {
        let full = receiver_service_data([1, 2, 3, 4], 2, "Test PC", None);
        let extended = build_advertisement_header(&full, true, Some(0x0083));
        let legacy = header_without_extended_bit(&extended);
        assert_eq!(legacy[0], 0x41);
        assert_eq!(&legacy[1..], &extended[1..]);
    }

    #[test]
    fn trailer_encodes_our_psm_not_the_pixels() {
        // Layout after the inner data: device_token(2) + mask + fields.
        let without = receiver_service_data([1, 2, 3, 4], 2, "PC", None);
        assert_eq!(without[without.len() - 1], 0x00, "no-extra-fields mask");
        let with = receiver_service_data([1, 2, 3, 4], 2, "PC", Some(0x0091));
        assert_eq!(&with[with.len() - 3..], &[0x01, 0x00, 0x91]);
        // Same bytes up to the trailer.
        assert_eq!(without[..without.len() - 1], with[..with.len() - 3]);
    }

    #[test]
    fn endpoint_id_roundtrips_through_service_data() {
        let eid = *b"AB12";
        let sd = receiver_service_data(eid, 2, "Linux PC", Some(128));
        assert_eq!(endpoint_id_from_service_data(&sd), Some(eid));
        assert_eq!(endpoint_id_from_service_data(&sd[..10]), None);
    }
}
