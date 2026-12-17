# OpenShare — Architecture (core_lib analysis)

Date: 2026-12-17
Scope: analysis of `upstream/core_lib` (crate `rqs_lib` 0.11.5, GPL-3.0) for
porting to Android (arm64-v8a first, min API 29, per SPEC.md). Read-only
analysis; no upstream files were modified and no compile was attempted.

## TL;DR

- The protocol heart — UKEY2 handshake, SecureMessage crypto, Nearby
  Connections / Nearby Sharing frame state machines, payload transfer,
  bandwidth-upgrade (BWU) negotiation — is already transport-generic:
  `InboundRequest<S: AsyncRead + AsyncWrite + Unpin>` (2,619 lines) and
  `OutboundRequest<S: AsyncRead + AsyncWrite + Unpin + WifiUpgradable>`
  (2,564 lines) run over TCP, an in-memory duplex, L2CAP, or RFCOMM without
  knowing which. This is the part worth keeping, and it is most of the value.
- Everything Bluetooth/Wi-Fi-host-specific is Linux-bound (`bluer`/BlueZ
  D-Bus, `btleplug`, NetworkManager via `nmcli`), but it is already
  cfg-gated: `blea`, `gatt`, `l2cap`, `ble_client`, `migratable`, `hotspot`
  compile only under `all(feature = "experimental", target_os = "linux")`,
  so they vanish on `aarch64-linux-android`. `ble.rs` (btleplug scan) is
  gated only on `experimental`, so Android builds must use
  `--no-default-features` (default = `experimental` = bluer + btleplug).
- What does **not** vanish, and needs work: several hundred lines of pure
  protocol code trapped inside the Linux-gated BLE modules (advertisement
  encode/decode, Bloom-filter header, weave framing, L2CAP command
  handshake, socket-control frames). That code must be extracted, not
  rewritten. Likewise the BWU "join/host a Wi-Fi network" calls inside
  `inbound.rs`/`outbound.rs` are direct calls to Linux functions
  (`join_wifi`, `start_hotspot`) and must become a platform callback.
- Recommendation: **Rust core via UniFFI (control plane) + a byte-pipe
  bridge for BLE streams, with all radio work in Kotlin.** Pure-Kotlin
  reimplementation would mean re-deriving ~5,200 lines of interop-tuned
  state machines (including undocumented quirks: Windows OS shim, BWU
  drain handshake, LAN-preference dance) and losing upstream fixes.
  Details and trade-offs in §5.

## 1. Module map

20 Rust files, 10,842 lines under `core_lib/src/`, plus 6 `.proto` files
(`device_to_device_messages`, `offline_wire_formats`, `securegcm`,
`securemessage`, `ukey`, `wire_format`) compiled by `build.rs` via
`prost-build`.

Classification: **(a)** protocol-pure, **(b)** transport-bound to Linux,
**(c)** mixed (protocol logic entangled with transport calls).

| Module | Lines | Class | Key deps / notes |
|---|---|---|---|
| `hdl/inbound.rs` | 2,619 | (c) | prost, p256, libaes, hmac/sha2, tokio. Generic over stream; BWU impl block is Linux-gated (see §3). File IO via `std::fs` + `get_download_dir()`. |
| `hdl/outbound.rs` | 2,564 | (c) | Same crypto/proto stack. Generic over stream + `WifiUpgradable`. Reads files by path; Wi-Fi join/host calls Linux-gated. |
| `hdl/ble_client.rs` | 847 | (c) | bluer (scan, L2CAP CoC dial, RFCOMM, raw SDP). Pure part: `decode_receiver_advert` (~90 lines) + SDP response parser. Linux-gated. |
| `hdl/blea.rs` | 829 | (c) | bluer advertising. Pure part (~430 lines): `receiver_service_data`, advertisement header, Murmur3/Bloom filter, hash. Linux-gated. |
| `hdl/gatt.rs` | 579 | (c) | bluer GATT server. Pure part: weave packet framing/reassembly, socket-control handling, bridging to `InboundRequest` over duplex. Linux-gated. |
| `hdl/l2cap.rs` | 591 | (c) | bluer L2CAP CoC server. Pure part: BleL2capPacket command handshake, u32-framed BLE-socket dialect, intro/ack control frames (`build_intro_frame`, `build_ack_frame`). Linux-gated. |
| `lib.rs` | 413 | (c) | `RQS` orchestrator; tokio TaskTracker/channels; spawns TCP server, mDNS, and (Linux) BLE advertiser/GATT/L2CAP. `sys_metrics` hostname. |
| `utils.rs` | 411 | (c), mostly (a) | Pure: endpoint-info encode/parse, mDNS name, ECDH keygen, HKDF, PIN derivation. Host-bound: `get_download_dir` (`directories`), `local_ipv4`/`same_subnet`/`is_not_self_ip` (`get_if_addrs`). |
| `manager.rs` | 376 | (c) | `TcpServer`: accept loop + outbound connect; BLE send path (`connect_ble`, bluer session/scan/dial) Linux-gated. |
| `listen.rs` | 337 | (c), portable | tokio `TcpListener` set with interface bind-list; `get_if_addrs` for resolution. Sockets work on Android; interface enumeration needs verification. |
| `hdl/hotspot.rs` | 296 | (b) | NetworkManager: shells out to `nmcli`/`iw` (`tokio::process::Command`) to host/join Wi-Fi; RAII guards tear down on drop. Linux-gated. |
| `hdl/ble.rs` | 272 | (b) | btleplug scan for 0xFE2C "sender nearby" beacon → pokes mDNS re-announce. Duty-cycled scan + suppressor counter. Gated on `experimental` only. |
| `hdl/mdns.rs` | 192 | (c) | `mdns-sd` (forked, branch `unsolicited`) `ServiceDaemon` register/unregister; visibility state machine is pure. Service type `_FC9F5ED42C8A._tcp.local.`, TXT `n` = endpoint info. |
| `hdl/mdns_discovery.rs` | 134 | (c) | `mdns-sd` browse; parses endpoint info (pure), probes candidate with a TCP connect. |
| `hdl/mod.rs` | 131 | (a) | `TransferState`, `InnerState` (keys, seq numbers, payload bookkeeping), module wiring + cfg gates. |
| `hdl/migratable.rs` | 86 | (c)/(b) | `MigratableStream` enum { Duplex, bluer L2CAP, bluer RFCOMM, Tcp } implementing AsyncRead/Write + `WifiUpgradable`. Concept is portable; variants are not. Linux-gated. |
| `hdl/info.rs` | 75 | (a) | `TransferMetadata`, `TransferPayload`, `InternalFileInfo` (holds `Option<std::fs::File>`). |
| `channel.rs` | 43 | (a) | `ChannelMessage`, `Message::{Lib, Client}`, `TransferAction`. |
| `bin.rs` | 35 | (b) | Desktop binary: `#[tokio::main]`, tracing-subscriber, Ctrl-C. Not shipped. |
| `errors.rs` | 12 | (a) | `AppError::NotAnError` sentinel. |
| `proto_src/*.proto` (6) | — | (a) | Generated into `sharing_nearby`, `securemessage`, `securegcm`, `location_nearby_connections` modules in `lib.rs`. |

Counts by file: **(a) pure: 4 files, 261 lines** (+ protos);
**(b) Linux-bound: 3 files, 603 lines**; **(c) mixed: 13 files, 9,978
lines**. The mixed bucket is misleadingly large: in the two big state
machines the transport-specific code is a small, well-isolated fraction
(§3), and in the BLE modules roughly half the lines are pure protocol
framing that happens to sit next to bluer calls.

## 2. Public API surface (what a host drives today)

`lib.rs` exports `RQS`, and re-exports `EndpointInfo`, `OutboundPayload`,
`TransferState`, `Visibility`, `SendInfo`, `DeviceType`. All modules
(`channel`, `errors`, `hdl`, `listen`, `manager`, `utils`) and the
generated proto modules are `pub`, so a fork can reach internals.

Host contract, as used by `examples/rx_service.rs` / `app_send.rs`:

1. Host creates a **tokio runtime** (`#[tokio::main]`); the library never
   creates one. `RQS::run().await` assumes a runtime context
   (`TaskTracker::spawn`).
2. `RQS::new(visibility, port, download_path, device_name)`, optional
   `set_bind(&[iface/ip…])`, then `run()` → returns
   `(mpsc::Sender<SendInfo>, broadcast::Receiver<()>)` (send requests in;
   "a sender is nearby" BLE alerts out).
3. Events out: `rqs.message_sender: broadcast::Sender<ChannelMessage>`
   (capacity 50). Host subscribes; `Message::Client` carries
   `{kind, state, metadata}` (PIN, file list, progress `ack_bytes`).
4. Consent/cancel in: host sends `ChannelMessage { id, msg:
   Message::Lib { action: ConsentAccept | ConsentDecline |
   TransferCancel } }` **into the same broadcast channel**; each transfer
   task subscribes and filters by `id`. Note: inbound `id` is the remote
   socket address string for TCP, but the constants `"ble-weave"` /
   `"ble-l2cap"` for BLE sessions — two simultaneous BLE inbound sessions
   would collide. The Android bridge should assign unique session ids.
5. Discovery: `rqs.discovery(broadcast::Sender<EndpointInfo>)` /
   `stop_discovery()`. Endpoints arrive as mDNS (`ip`/`port`) or BLE
   (`ble_addr`/`ble_psm`, id `ble://<name>`).
6. Send: push `SendInfo { id, name, addr, ob: OutboundPayload::Files(Vec<String>), ble }`
   into the mpsc from `run()`. Files are **filesystem paths** only (no
   text/URL send yet — `OutboundPayload` has one variant).
7. `change_visibility(Visibility)`, `set_device_name`, `set_download_path`,
   `stop().await` (cancels token, waits TaskTracker).

Global state to be aware of: `DEVICE_NAME` and `CUSTOM_DOWNLOAD` are
process-wide `Lazy<RwLock<…>>`; `ENDPOINT_IDENTITY` (16 random bytes) is
shared between mDNS TXT and BLE advert so phones merge the two sightings
into one target — the Android side must preserve that invariant (same
endpoint_id + identity across mDNS, BLE advert, GATT slot 0).

Hardcoded desktop assumptions to fix in the fork: `DeviceType::Laptop`
in `lib.rs` (BLE advert), `mdns.rs` (service build), and
`outbound.rs::send_connection_request` (endpoint_info) → `Phone`.
The `OsType::Windows` shim in connection responses is deliberate interop
(GmsCore only does dynamic role switch for Android⇄Windows) — keep it,
even on Android, until tested otherwise; a real Android receiver
advertises Android, so this needs an on-device A/B test (see §7).

## 3. Coupling points (exact)

### 3.1 Already decoupled — reuse as-is

- `InboundRequest<S>` / `OutboundRequest<S>`: handshake, UKEY2, crypto,
  introduction/consent, payload chunking, keep-alive, AUTO_RESUME,
  BWU frame construction and drain handshake
  (`drain_prior_channel`, LAST_WRITE/SAFE_TO_CLOSE) are stream-generic.
  The GATT/L2CAP servers already bridge BLE bytes into these via
  `tokio::io::duplex(64 KiB)` — the exact pattern the Kotlin bridge needs.
- `WifiUpgradable` trait (`outbound.rs`): `is_low_bandwidth()`,
  `upgrade_to_tcp(TcpStream)`, `unsent_bytes()`. `TcpStream` impl is
  portable except `tcp_unsent_bytes` (Linux `TIOCOUTQ` ioctl via `libc`,
  already `cfg(target_os = "linux")` with a `None` fallback — Android
  gets the fallback; fine).
- Advertisement/endpoint codecs: `receiver_service_data`,
  `build_advertisement_header`, `decode_receiver_advert`,
  `gen_mdns_name`, `gen_mdns_endpoint_info`, `parse_mdns_endpoint_info`.

### 3.2 Entanglements to cut

1. **`InboundRequest<MigratableStream>::do_bwu`** (whole second impl
   block in `inbound.rs`, Linux-gated): offers WIFI_LAN (binds its own
   `TcpListener`, accept loop interleaved with reading the BLE channel),
   `try_role_switch_join` → `crate::hdl::join_wifi(ssid, password)`
   (nmcli), `do_bwu_hotspot` → `crate::hdl::start_hotspot()` (nmcli);
   guards stored in cfg-gated fields `hotspot_guard`/`join_guard`.
   The negotiation logic is pure; only join/host + guard lifetime are
   platform calls.
2. **`OutboundRequest::try_wifi_upgrade_client`**: compiled on all
   platforms; WIFI_LAN branch is portable (plain `TcpStream::connect`),
   but `join_and_upgrade` and `host_wifi_upgrade` are Linux-gated and
   the non-Linux path just `return Ok(false)` for WIFI_DIRECT/HOTSPOT
   offers and role-switch requests. On Android those two branches must
   call the Kotlin Wi-Fi platform instead of giving up.
3. **`MigratableStream`** variants hold `bluer::l2cap::Stream` /
   `bluer::rfcomm::Stream`. Android replacement: enum
   `{ Duplex(DuplexStream), Tcp(TcpStream) }` is sufficient if Kotlin
   pumps L2CAP/RFCOMM/GATT bytes through a duplex — Rust never needs the
   real Bluetooth socket. `upgrade_to_tcp` then swaps Duplex→Tcp.
4. **`lib.rs::run` / `discovery`**: spawn `BleListener` (btleplug),
   `ReceiverAdvertiser`, `ReceiverGattServer`, `L2capServer`,
   `BleAdvertiser` (0xFE2C sender beacon), `ble_discovery` — all
   cfg-gated out on Android, leaving TCP + mDNS only. The Android fork
   replaces these spawn sites with bridge registrations (§4) and must
   keep the shared `endpoint_id` plumbing.
5. **`manager.rs::TcpServer::connect_ble`**: bluer session, re-scan by
   name (`scan_once`), `dial` (L2CAP CoC or RFCOMM via SDP lookup),
   medium selection by payload size (≤1 MiB stays BLE). Logic (retry
   ladder, medium choice) is portable; scan/dial are Kotlin's job.
6. **File IO by path**: inbound `accept_transfer` does
   `File::create(get_download_dir()/name)` with clash-renaming, writes
   via `write_all_at` (unix `FileExt` — fine on Android); outbound
   `process_paired_key_result` opens `OutboundPayload::Files` paths,
   `mime_guess::from_path`, metadata via unix `MetadataExt::size`.
   Android scoped storage: paths only work inside app-private dirs.
   Bridge must copy SAF/MediaStore content to/from app-private files,
   or the fork gains an fd/stream-based file provider (§4.3).
7. **Interface enumeration**: `utils::local_ipv4/listen_ipv4/same_subnet`,
   `listen.rs` bind resolution, `mdns_discovery::is_not_self_ip` use
   `get_if_addrs`. Used to pick BWU path and advertise LAN address.
   Must be verified on Android (netlink restrictions vary by version);
   fallback is Kotlin supplying the Wi-Fi IP via `WifiManager`/
   `ConnectivityManager`.
8. **Env-var knobs**: `PACKET_BLE_L2CAP`, `PACKET_BLE_SEND`,
   `PACKET_PREFER_BLE`, `PACKET_BLE_ADVERT`, `PACKET_SEND_META`,
   `PACKET_BWU_LAN_PREF` — replace with bridge config flags.
9. **Scan/advertise arbitration**: `BleScanSuppressor` /
   `BleDiscoverySuppressor` atomic counters (in `ble.rs`/`ble_client.rs`)
   coordinate radio airtime. The *policy* (don't scan during a session
   or while advertising) must move to Kotlin's BLE manager.

## 4. Bridge design (Kotlin ⇄ Rust)

### 4.1 Principle: Rust owns protocol, Kotlin owns radios

Kotlin provides byte streams and radio operations; Rust never touches
Bluetooth/Wi-Fi APIs. TCP sockets stay in Rust (tokio works on Android;
no permission beyond INTERNET). mDNS: keep `mdns-sd` in Rust initially
(Kotlin only acquires `WifiManager.MulticastLock`), fall back to
`NsdManager` behind the same interface if the fork misbehaves on
China ROMs.

### 4.2 Interfaces Kotlin must provide

Control plane (UniFFI callback interfaces, called from Rust):

```kotlin
interface WifiPlatform {           // BWU join/host — replaces hotspot.rs
    suspend fun joinNetwork(ssid: String, password: String): WifiSession?
    // WifiP2pManager.connect (group-owner creds) or WifiNetworkSpecifier;
    // returns when IP assigned; session.close() leaves/restores.
    suspend fun hostNetwork(): HostedNetwork?
    // WifiP2pManager.createGroup or startLocalOnlyHotspot;
    // returns ssid/password/gateway/frequency; close() tears down.
    fun localIpv4(): String?       // fallback if get_if_addrs is blind
}
interface TransferListener {       // replaces broadcast ChannelMessage
    fun onTransferEvent(id: String, kind: Kind, state: State, meta: Metadata?)
    fun onEndpointFound(ep: EndpointInfo)
    fun onSenderNearby()           // 0xFE2C beacon seen → UI hint + mDNS resend
}
```

Data plane (byte pipes; Kotlin pumps, Rust consumes as AsyncRead/Write):

```kotlin
interface BlePlatform {
    fun startReceiverAdvert(endpointId: ByteArray, deviceName: String, psm: Int?)
    // BluetoothLeAdvertiser: extended advert (full 0xFEF3 service data)
    // + legacy 15-byte header instance, mirroring blea.rs "dual" mode.
    // Advert bytes built by Rust (receiver_service_data) and passed down.
    fun startSenderBeacon()        // 0xFE2C FastInit advert while discovering
    fun startScan(filter: ScanKind) // 0xFE2C senders / 0xFEF3 receivers;
                                    // raw service-data bytes → Rust decoder
    fun openGattServer(slot0Advert: ByteArray)  // BluetoothGattServer:
                                    // slot-0 read + weave write/notify chars
    fun listenL2cap(): Int         // listenUsingInsecureL2capChannel → PSM
    suspend fun connectL2cap(addr: String, psm: Int): BytePipe
    suspend fun connectRfcomm(mac: String): BytePipe  // Samsung path,
                                    // NearbySharing service UUID
}
```

Rust-side additions in the fork (small, upstreamable):

- Extract pure BLE protocol code out of the Linux-gated modules into a
  platform-free module (advert encode/decode, header/Bloom, weave
  framing, L2CAP command handshake, intro/ack frames, SDP parse).
- `attach_ble_session(pipe, kind)` — runs weave/L2CAP bridging +
  `InboundRequest<MigratableStream>` exactly as `gatt.rs`/`l2cap.rs`
  do today, with a unique session id and BWU enabled.
- `send_via_pipe(pipe, SendInfo)` — outbound twin of
  `manager::connect_ble` minus scan/dial.
- Generalize `MigratableStream` to `{ Duplex, Tcp }`; ungate
  `do_bwu`/`join_and_upgrade`/`host_wifi_upgrade` and route
  join/host through `WifiPlatform` (guard = session handle).
- Config struct replacing env vars + `DeviceType::Phone`.

Byte-pipe mechanics: bounded channel of `ByteArray` chunks each way
(backpressure matters — weave notify is MTU-fragmented and the phone
flow-controls on PACKET_ACK; the ack/intro framing stays in Rust).
Kotlin BLE callbacks must never block: enqueue and return. Chunk size
≤ negotiated MTU−3 on GATT notify; L2CAP/RFCOMM are stream sockets, pump
with a dedicated thread per socket (blocking `BluetoothSocket` IO).

### 4.3 Files

MVP: Kotlin copies picked/shared files into app-private storage, passes
paths to Rust; received files land in app-private `Download` staging,
Kotlin publishes to MediaStore `Download/OpenShare` on `Finished` and
deletes staging. This avoids forking file IO. Later optimization:
fd-based provider (`ParcelFileDescriptor` → Rust `File::from_raw_fd`)
to skip copies for large files.

### 4.4 Threading / async model

- One tokio multi-thread runtime created in Rust (2–4 worker threads),
  started once from JNI/UniFFI init; `RQS` and all transfer tasks live
  on it. This matches upstream's assumptions (`TaskTracker`,
  broadcast/mpsc/watch, `CancellationToken`).
- Kotlin → Rust calls are non-blocking enqueues (consent, cancel, send
  request, scan results, pipe bytes). Rust → Kotlin callbacks
  (`TransferListener`, `WifiPlatform`) fire on tokio threads; Kotlin
  side immediately hops to its own dispatcher/main as needed.
  `WifiPlatform` suspend functions are awaited by Rust via UniFFI async
  callback support — the one place Rust genuinely blocks on Kotlin
  (join/host can take 5–15 s; BWU code already tolerates that with
  deadlines and keeps reading the BLE channel meanwhile — preserve
  that interleaving, do not serialize it away).
- Foreground service (Kotlin) owns process lifetime during transfers;
  Rust runtime must survive Activity recreation — bind it to the
  service/Application, not the Activity.

## 5. Rust-via-bridge vs pure-Kotlin reimplementation

| | Rust core + Kotlin transports (recommended) | Pure Kotlin |
|---|---|---|
| Protocol code | Reuse ~5,200 lines of state machines + ~700 lines BLE framing as-is | Rewrite all of it: UKEY2, SecureMessage, introduction/consent, payload, BWU negotiation + drain, AUTO_RESUME, weave, advert codecs |
| Interop quirks | Inherited: Windows OS shim, LAN-preference dance, role-switch, plaintext-after-upgrade, chunk sizing, PIN derivation | Must be rediscovered by testing against Pixel/Samsung/Windows; each is a multi-day debug loop |
| Upstream fixes | Merge/rebase on open-quickshare as Google changes protocol | Manual port of every upstream change, forever |
| Transport work | Kotlin either way (advertise/scan/GATT/L2CAP/RFCOMM/Wi-Fi Direct/mDNS lock) — ~40% of total effort, identical in both | Same |
| Build complexity | cargo-ndk + UniFFI codegen in Gradle; .so per ABI; NDK in CI | Plain Android build; easier F-Droid |
| Debugging | Two languages; Rust panics must be caught at FFI boundary; logcat via `log` crate → android_logger | Single stack, Android Studio profiler |
| APK size | +~2–4 MB per ABI (tokio+prost+crypto, LTO) | Baseline |
| License | GPL-3.0 (inherited) | Still GPL-3.0 if derived from core_lib logic — no licensing win unless clean-room, which forfeits the quirks above |

The deciding factor: the hard part of Quick Share interop is not the
documented protocol, it is the undocumented behaviour already encoded
in `inbound.rs`/`outbound.rs` (the comments read as a field log of
Pixel/Samsung/Windows quirks). Reimplementing in Kotlin spends the
project's budget re-earning that knowledge. The bridge cost is bounded
and one-time.

UniFFI vs hand-written JNI: UniFFI for the control plane (records,
enums, callback interfaces, async) — the API surface is wide
(metadata, endpoints, states) and hand-marshalling it in JNI is
error-prone. Keep the byte-pipe on the same UniFFI surface
(`ByteArray` chunks) unless profiling shows copy overhead matters
(it shouldn't: BLE MTU-sized chunks; bulk data moves over TCP inside
Rust). If UniFFI async callbacks prove flaky on target ROMs, fallback
is hand JNI with the identical interface design — no architecture
change.

## 6. Cargo changes for `aarch64-linux-android`

Build with `--no-default-features` until the fork re-gates features.
Per-dependency disposition (from `Cargo.toml`; compile itself is
another agent's task):

| Dep | Disposition |
|---|---|
| `bluer` (linux target cfg, `experimental`) | Already excluded on Android (`target_os != "linux"`). Keep gated; never enable. |
| `btleplug` (`experimental`, unconditional target) | **Must not enable** — pulls BlueZ D-Bus stack via `ble.rs`. `--no-default-features` or split feature `ble-scan` ≠ Android. |
| `dbus` (aarch64+linux cfg, vendored) | Already excluded on Android. |
| `libc` (linux cfg) | Excluded; `tcp_unsent_bytes` fallback compiles. (Android is unix — `FileExt`/`MetadataExt` still available via std.) |
| `mdns-sd` (git fork `unsolicited`) | Pure Rust sockets; expected to compile. Runtime needs MulticastLock. Verify fork has no Linux-only cfg. |
| `sys_metrics` (git) | **Risk**: used only for hostname (`lib.rs`). Likely Linux `/proc`-based; stub/replace with Kotlin-supplied device name and drop the dep on Android. |
| `directories` | Compiles; on Android `UserDirs` likely returns `None`/unusable paths → `get_download_dir()` falls back to `/`. Must always `set_download_path` to app-private dir; better, cfg-out and require explicit path. |
| `get_if_addrs` | Compiles (getifaddrs). Runtime visibility of Wi-Fi IP on Android 10+ must be verified on device; have Kotlin fallback (§4.2). |
| `tokio` features `signal`, `process` | `process` only used by `hotspot.rs` (gated out) — drop both features on Android; keep `rt-multi-thread, net, sync, time, io-util, macros`. |
| `tracing-subscriber` | Only `bin.rs`/examples; move to dev-dependencies or cfg-out; use `log` + android_logger in the bridge crate. |
| `p256` (`getrandom`), `rand` | Fine on Android (getrandom uses `getentropy`/arc4random path). Verify no `std` RNG seeding issue in app sandbox. |
| `prost` / `prost-build` | Fine; build host needs `protoc` (Cross.toml already installs it for aarch64-gnu; cargo-ndk host needs it too). |
| `libaes`, `hkdf`, `hmac`, `sha2`, `num-bigint`, `base64`, `hex`, `bytes`, `uuid`, `mime_guess`, `serde`, `anyhow`, `once_cell`, `futures`, `log` | Pure Rust; no action. |
| `[[bin]] core_bin` | Exclude from Android build (`--lib`); bin pulls tracing + signal. |
| Profile | `lto=true, codegen-units=1` already set; add `panic=unwind` explicitly (default) so FFI boundary can catch; consider `strip` for APK size. |

Suggested fork feature layout: `default = []`,
`linux-desktop = ["bluer", "btleplug"]` (upstream behaviour),
`android-bridge` in a separate crate depending on `rqs_lib` with
UniFFI scaffolding — keeps upstream merges clean.

## 7. Next steps

### M0 — Proof (core compiles; BLE advert visible to a real sender)

1. Fork `core_lib` into the repo (GPL-3.0, keep upstream remote for
   merges). Apply §6 gating; confirm `cargo ndk -t arm64-v8a build
   --lib --no-default-features` (toolchain agent).
2. Extract pure BLE advert code (`receiver_service_data`,
   `build_advertisement_header`) from `blea.rs` into a platform-free
   module; expose via UniFFI; unit-test byte-identical output vs
   upstream golden tests.
3. Minimal Kotlin app: permissions (BLUETOOTH_ADVERTISE/SCAN/CONNECT,
   NEARBY_WIFI_DEVICES), `BluetoothLeAdvertiser` dual advert
   (extended full + legacy header, 0xFEF3), device name setting.
   Success = Pixel/Samsung Quick Share send sheet lists the phone.
   Test on POCO F4 (global MIUI) first; note China-ROM advertiser
   quirks separately.
4. GATT server with slot-0 read (static advert bytes) so phones that
   fetch slot 0 don't stall — still no transfer.

### M1 — Receive (LAN first, then no-shared-network)

1. Wire `RQS` lifecycle into a foreground service; `TransferListener`
   → Compose consent UI (PIN, file list, accept/reject); staging dir +
   MediaStore publish.
2. mDNS advertise via `mdns-sd` + MulticastLock; TCP receive over
   shared Wi-Fi from a normal Android phone. Verify `get_if_addrs`
   and mDNS visibility on MIUI; A/B the `OsType::Windows` shim and
   `DeviceType::Phone` change.
3. BLE session attach: GATT weave + L2CAP listener in Kotlin →
   byte-pipe → `attach_ble_session`; BWU WIFI_LAN offer so a sender
   that found us over BLE upgrades to LAN TCP.
4. No-shared-network path: `WifiPlatform.joinNetwork/hostNetwork`
   (WifiP2pManager group / LocalOnlyHotspot), ungate `do_bwu` role
   switch + hotspot branches onto it. Success = receive with both
   phones off Wi-Fi.
5. Scan-side duty-cycling policy ported to Kotlin (suppress scan
   during session/advertising) before enabling 0xFE2C sender-beacon
   listening.

M2 (send) then reuses the same pipes in reverse: Kotlin scan for
0xFEF3 → Rust `decode_receiver_advert` → `connectL2cap`/`connectRfcomm`
→ `send_via_pipe`, with `try_wifi_upgrade_client` join/host branches
on `WifiPlatform`.

## 8. Risks specific to this architecture

- **Extended advertising support** varies (API 26+ API, but controller
  support and China-ROM restrictions differ). The legacy-header +
  GATT slot-0 path is the fallback — it must work, not just the
  extended advert.
- **L2CAP CoC**: `listenUsingInsecureL2capChannel` needs API 29+ and
  gives a dynamic PSM that must be in the advert before advertising
  starts; PSM changes across restarts are fine (advert rebuilt), but
  advert + listener startup ordering matters.
- **Wi-Fi Direct on China ROMs**: group creation may need location
  permission/GPS on some versions and fails silently on others
  (SPEC risk 2). `WifiNetworkSpecifier` join shows a system dialog —
  acceptable during a user-initiated transfer, but UX must explain it.
- **Broadcast channel capacity 50** with progress events at ~20 Hz:
  a slow Kotlin consumer can lag and miss consent-state events.
  Bridge should drain on a dedicated thread and coalesce progress.
- **Upstream drift**: the fork touches `lib.rs`, `manager.rs`,
  `inbound.rs`, `outbound.rs` spawn/cfg sites. Keep changes minimal
  and mechanical (cfg + trait call) to keep merges cheap; propose
  the pure-BLE-module extraction upstream.
