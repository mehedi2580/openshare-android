//! Android JNI bridge (`org.openshare.android.bridge.NativeBridge`).
//!
//! Kotlin owns the radios (BLE advertising/GATT/L2CAP, Wi-Fi Direct/hotspot);
//! this module owns the protocol: a tokio runtime + [`RQS`] (TCP + mDNS
//! receiver), the transport-generic weave/L2CAP session runners from
//! [`crate::hdl::ble_proto`] fed by Kotlin byte pipes, and a
//! [`WifiPlatform`] that calls back into the Kotlin `NativeListener` for
//! bandwidth-upgrade join/host.
//!
//! Threading: `nativeStart`/`nativeStop` block the calling thread
//! (`block_on`) and must not be called from inside a `NativeListener`
//! callback. Listener callbacks fire on tokio worker threads; Kotlin must
//! not block them for long (except `joinNetwork`/`hostNetwork`, which are
//! called from `spawn_blocking` threads and are expected to block).

use std::any::Any;
use std::collections::HashMap;
use std::ffi::CString;
use std::future::Future;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use jni::objects::{GlobalRef, JByteArray, JClass, JObject, JObjectArray, JString, JValue};
use jni::sys::{jboolean, jobject};
use jni::{JNIEnv, JavaVM};
use once_cell::sync::Lazy;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Runtime;
use tokio::sync::{broadcast, mpsc};

use crate::channel::{ChannelMessage, Message, MessageClient, TransferAction, TransferKind};
use crate::hdl::ble_proto::{build_advertisement_header, header_without_extended_bit};
use crate::hdl::info::TransferPayload;
use crate::hdl::{HostedNetwork, Visibility, WifiPlatform, set_wifi_platform};
use crate::{DeviceType, RQS};

// ---------------------------------------------------------------------------
// Logging to logcat via liblog (no extra dependency).

struct AndroidLogger;

#[link(name = "log")]
unsafe extern "C" {
    fn __android_log_write(prio: i32, tag: *const std::ffi::c_char, text: *const std::ffi::c_char)
        -> i32;
}

impl log::Log for AndroidLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Debug
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let prio = match record.level() {
            log::Level::Error => 6,
            log::Level::Warn => 5,
            log::Level::Info => 4,
            log::Level::Debug => 3,
            log::Level::Trace => 2,
        };
        let mut msg = format!("{}", record.args());
        msg.retain(|c| c != '\0');
        if msg.len() > 8192 {
            msg.truncate(8192);
        }
        if let (Ok(tag), Ok(text)) = (CString::new("OpenShareRust"), CString::new(msg)) {
            // SAFETY: both C strings outlive the call; liblog copies them.
            unsafe { __android_log_write(prio, tag.as_ptr(), text.as_ptr()) };
        }
    }

    fn flush(&self) {}
}

static LOGGER: AndroidLogger = AndroidLogger;

fn init_logger() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = log::set_logger(&LOGGER);
        log::set_max_level(log::LevelFilter::Debug);
    });
}

// ---------------------------------------------------------------------------
// Kotlin listener handle: every call attaches the current thread.

struct ListenerHandle {
    vm: JavaVM,
    listener: GlobalRef,
}

impl ListenerHandle {
    /// Attach this thread and run `f` with the env + listener object.
    /// Any pending Java exception is cleared afterwards.
    fn with_env<R>(&self, f: impl FnOnce(&mut JNIEnv<'_>, &JObject<'_>) -> Option<R>) -> Option<R> {
        let mut guard = self.vm.attach_current_thread().ok()?;
        let env: &mut JNIEnv<'_> = &mut guard;
        let result = f(env, self.listener.as_obj());
        if env.exception_check().unwrap_or(false) {
            warn!("android_bridge: cleared pending Java exception from listener call");
            let _ = env.exception_clear();
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn on_event(
        &self,
        id: &str,
        kind: &str,
        state: &str,
        pin: Option<&str>,
        device_name: Option<&str>,
        files_json: Option<&str>,
        total_bytes: i64,
        ack_bytes: i64,
        saved_paths_json: Option<&str>,
        destination: Option<&str>,
    ) {
        self.with_env(|env, listener| {
            let objs = [
                jstring(env, Some(id))?,
                jstring(env, Some(kind))?,
                jstring(env, Some(state))?,
                jstring(env, pin)?,
                jstring(env, device_name)?,
                jstring(env, files_json)?,
                jstring(env, saved_paths_json)?,
                jstring(env, destination)?,
            ];
            let args = [
                JValue::Object(&objs[0]),
                JValue::Object(&objs[1]),
                JValue::Object(&objs[2]),
                JValue::Object(&objs[3]),
                JValue::Object(&objs[4]),
                JValue::Object(&objs[5]),
                JValue::Long(total_bytes),
                JValue::Long(ack_bytes),
                JValue::Object(&objs[6]),
                JValue::Object(&objs[7]),
            ];
            env.call_method(
                listener,
                "onEvent",
                "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;\
                 Ljava/lang/String;Ljava/lang/String;JJLjava/lang/String;Ljava/lang/String;)V",
                &args,
            )
            .ok()?;
            Some(())
        });
    }

    fn on_weave_notify(&self, session_id: &str, packet: &[u8]) {
        self.with_env(|env, listener| {
            let sid = jstring(env, Some(session_id))?;
            let pkt: JObject<'_> = env.byte_array_from_slice(packet).ok()?.into();
            env.call_method(
                listener,
                "onWeaveNotify",
                "(Ljava/lang/String;[B)V",
                &[JValue::Object(&sid), JValue::Object(&pkt)],
            )
            .ok()?;
            Some(())
        });
    }

    fn on_pipe_bytes(&self, session_id: &str, bytes: &[u8]) {
        self.with_env(|env, listener| {
            let sid = jstring(env, Some(session_id))?;
            let data: JObject<'_> = env.byte_array_from_slice(bytes).ok()?.into();
            env.call_method(
                listener,
                "onPipeBytes",
                "(Ljava/lang/String;[B)V",
                &[JValue::Object(&sid), JValue::Object(&data)],
            )
            .ok()?;
            Some(())
        });
    }

    fn on_pipe_closed(&self, session_id: &str) {
        self.with_env(|env, listener| {
            let sid = jstring(env, Some(session_id))?;
            env.call_method(
                listener,
                "onPipeClosed",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&sid)],
            )
            .ok()?;
            Some(())
        });
    }

    /// Blocking: Kotlin waits for the join (with its own timeout).
    fn join_network(&self, ssid: &str, password: &str) -> bool {
        self.with_env(|env, listener| {
            let ssid = jstring(env, Some(ssid))?;
            let password = jstring(env, Some(password))?;
            env.call_method(
                listener,
                "joinNetwork",
                "(Ljava/lang/String;Ljava/lang/String;)Z",
                &[JValue::Object(&ssid), JValue::Object(&password)],
            )
            .ok()?
            .z()
            .ok()
        })
        .unwrap_or(false)
    }

    /// Blocking: returns `[ssid, password, gateway, frequency]`.
    fn host_network(&self) -> Option<(String, String, String, i32)> {
        self.with_env(|env, listener| {
            let result = env
                .call_method(listener, "hostNetwork", "()[Ljava/lang/String;", &[])
                .ok()?
                .l()
                .ok()?;
            if result.is_null() {
                return None;
            }
            // SAFETY: the declared return type is String[].
            let array = unsafe { JObjectArray::from_raw(result.as_raw()) };
            if env.get_array_length(&array).ok()? < 4 {
                return None;
            }
            let mut parts: Vec<String> = Vec::with_capacity(4);
            for i in 0..4 {
                let element = env.get_object_array_element(&array, i).ok()?;
                if element.is_null() {
                    return None;
                }
                // SAFETY: elements of a String[] are Strings.
                let jstr = unsafe { JString::from_raw(element.as_raw()) };
                parts.push(env.get_string(&jstr).ok()?.into());
            }
            let frequency = parts[3].trim().parse::<i32>().unwrap_or(-1);
            Some((
                parts[0].clone(),
                parts[1].clone(),
                parts[2].clone(),
                frequency,
            ))
        })
    }

    fn release_wifi(&self) {
        self.with_env(|env, listener| {
            env.call_method(listener, "releaseWifi", "()V", &[]).ok()?;
            Some(())
        });
    }
}

fn jstring<'local>(env: &mut JNIEnv<'local>, value: Option<&str>) -> Option<JObject<'local>> {
    match value {
        Some(s) => env.new_string(s).ok().map(Into::into),
        None => Some(JObject::null()),
    }
}

// ---------------------------------------------------------------------------
// WifiPlatform over the Kotlin listener. join/host block in Kotlin, so they
// run on spawn_blocking threads; the guard releases Wi-Fi on drop.

struct JniWifiPlatform {
    listener: Arc<ListenerHandle>,
}

struct WifiReleaseGuard {
    listener: Arc<ListenerHandle>,
}

impl Drop for WifiReleaseGuard {
    fn drop(&mut self) {
        self.listener.release_wifi();
    }
}

impl WifiPlatform for JniWifiPlatform {
    fn join<'a>(
        &'a self,
        ssid: &'a str,
        password: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn Any + Send + Sync>, anyhow::Error>> + Send + 'a>>
    {
        let listener = self.listener.clone();
        let ssid = ssid.to_string();
        let password = password.to_string();
        Box::pin(async move {
            let joined = tokio::task::spawn_blocking({
                let listener = listener.clone();
                move || listener.join_network(&ssid, &password)
            })
            .await
            .map_err(|e| anyhow::anyhow!("joinNetwork task failed: {e}"))?;
            if !joined {
                anyhow::bail!("Kotlin joinNetwork returned false");
            }
            Ok(Box::new(WifiReleaseGuard { listener }) as Box<dyn Any + Send + Sync>)
        })
    }

    fn host<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<HostedNetwork, anyhow::Error>> + Send + 'a>> {
        let listener = self.listener.clone();
        Box::pin(async move {
            let hosted = tokio::task::spawn_blocking({
                let listener = listener.clone();
                move || listener.host_network()
            })
            .await
            .map_err(|e| anyhow::anyhow!("hostNetwork task failed: {e}"))?
            .ok_or_else(|| anyhow::anyhow!("Kotlin hostNetwork returned null"))?;
            let (ssid, password, gateway, frequency) = hosted;
            let gateway: Ipv4Addr = gateway
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("hostNetwork gateway '{gateway}' is not IPv4"))?;
            Ok(HostedNetwork {
                ssid,
                password,
                gateway,
                frequency,
                guard: Box::new(WifiReleaseGuard { listener }),
            })
        })
    }
}

// ---------------------------------------------------------------------------
// Global bridge state.

struct PipeSession {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    /// Set when Kotlin ends the pipe itself, to suppress the echo
    /// `onPipeClosed` when the Rust side then reaches EOF.
    closed_by_kotlin: Arc<AtomicBool>,
}

#[derive(Default)]
struct BridgeState {
    rqs: Option<RQS>,
    /// Kept alive for the run: dropping it would spin TcpServer's select.
    send_tx: Option<mpsc::Sender<crate::SendInfo>>,
    message_sender: Option<broadcast::Sender<ChannelMessage>>,
    advert: Option<Vec<u8>>,
    endpoint_id: Option<[u8; 4]>,
    tcp_port: Option<u16>,
    listener: Option<Arc<ListenerHandle>>,
    event_task: Option<tokio::task::JoinHandle<()>>,
    weave_sessions: HashMap<String, mpsc::UnboundedSender<Vec<u8>>>,
    pipe_sessions: HashMap<String, PipeSession>,
}

static STATE: Lazy<Mutex<BridgeState>> = Lazy::new(|| Mutex::new(BridgeState::default()));
static RUNTIME: Lazy<Mutex<Option<Arc<Runtime>>>> = Lazy::new(|| Mutex::new(None));

fn runtime() -> Arc<Runtime> {
    let mut guard = RUNTIME.lock().unwrap();
    if let Some(rt) = guard.as_ref() {
        return rt.clone();
    }
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .thread_name("openshare-rust")
            .build()
            .expect("tokio runtime"),
    );
    *guard = Some(rt.clone());
    rt
}

fn existing_runtime() -> Option<Arc<Runtime>> {
    RUNTIME.lock().unwrap().clone()
}

/// Stop the current run (if any) and clear all sessions. Caller holds STATE.
fn stop_locked(state: &mut BridgeState) {
    state.weave_sessions.clear();
    for (_, pipe) in state.pipe_sessions.drain() {
        pipe.closed_by_kotlin.store(true, Ordering::SeqCst);
        drop(pipe.tx);
    }
    if let Some(mut rqs) = state.rqs.take() {
        if let Some(rt) = existing_runtime() {
            rt.block_on(rqs.stop());
        }
    }
    state.send_tx = None;
    state.message_sender = None;
    state.advert = None;
    state.endpoint_id = None;
    state.tcp_port = None;
    state.listener = None;
    if let Some(task) = state.event_task.take() {
        task.abort();
    }
    set_wifi_platform(None);
}

struct SessionSnapshot {
    message_sender: broadcast::Sender<ChannelMessage>,
    tcp_port: u16,
    endpoint_id: Option<[u8; 4]>,
    advert: Vec<u8>,
    listener: Arc<ListenerHandle>,
}

fn session_snapshot() -> Option<SessionSnapshot> {
    let state = STATE.lock().unwrap();
    Some(SessionSnapshot {
        message_sender: state.message_sender.clone()?,
        tcp_port: state.tcp_port?,
        endpoint_id: state.endpoint_id,
        advert: state.advert.clone()?,
        listener: state.listener.clone()?,
    })
}

// ---------------------------------------------------------------------------
// Event forwarding: broadcast ChannelMessage -> listener.onEvent.

fn json_string_array(items: &[String]) -> String {
    let mut out = String::from("[");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('"');
        for c in item.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
    }
    out.push(']');
    out
}

async fn forward_events(mut rx: broadcast::Receiver<ChannelMessage>, listener: Arc<ListenerHandle>) {
    loop {
        let msg = match rx.recv().await {
            Ok(msg) => msg,
            Err(broadcast::error::RecvError::Lagged(n)) => {
                warn!("android_bridge: event forwarder lagged by {n}, continuing");
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => break,
        };
        let Message::Client(client) = &msg.msg else {
            continue; // Lib actions are ours, not events.
        };
        forward_one(&listener, &msg.id, client);
    }
}

fn forward_one(listener: &ListenerHandle, id: &str, client: &MessageClient) {
    let kind = match client.kind {
        TransferKind::Inbound => "Inbound",
        TransferKind::Outbound => "Outbound",
    };
    let state = client
        .state
        .as_ref()
        .map(|s| format!("{s:?}"))
        .unwrap_or_default();
    let meta = client.metadata.as_ref();
    let files_json = meta.and_then(|m| match &m.payload {
        Some(TransferPayload::Files(files)) => Some(json_string_array(files)),
        _ => None,
    });
    let saved_paths_json = meta
        .and_then(|m| m.saved_paths.as_ref())
        .map(|paths| json_string_array(paths));
    listener.on_event(
        id,
        kind,
        &state,
        meta.and_then(|m| m.pin_code.as_deref()),
        meta.and_then(|m| m.source.as_ref().map(|s| s.name.as_str())),
        files_json.as_deref(),
        meta.map(|m| m.total_bytes as i64).unwrap_or(0),
        meta.map(|m| m.ack_bytes as i64).unwrap_or(0),
        saved_paths_json.as_deref(),
        meta.and_then(|m| m.destination.as_deref()),
    );
}

// ---------------------------------------------------------------------------
// JNI entry points. Every one catches panics at the boundary.

fn guard<T>(name: &str, f: impl FnOnce() -> T) -> Option<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(v) => Some(v),
        Err(_) => {
            error!("android_bridge: panic in {name}");
            None
        }
    }
}

fn read_jstring(env: &mut JNIEnv<'_>, value: &JString<'_>) -> Option<String> {
    if value.as_raw().is_null() {
        return None;
    }
    env.get_string(value).ok().map(Into::into)
}

fn start(
    env: &mut JNIEnv<'_>,
    device_name: &JString<'_>,
    download_dir: &JString<'_>,
    l2cap_psm: i32,
    listener_obj: &JObject<'_>,
) -> Option<Vec<Vec<u8>>> {
    if tokio::runtime::Handle::try_current().is_ok() {
        error!("android_bridge: nativeStart called from a listener callback; ignoring");
        return None;
    }
    let device_name = read_jstring(env, device_name)?;
    let download_dir = read_jstring(env, download_dir)?;
    if listener_obj.is_null() {
        return None;
    }
    let vm = env.get_java_vm().ok()?;
    let listener = Arc::new(ListenerHandle {
        vm,
        listener: env.new_global_ref(listener_obj).ok()?,
    });
    let psm = (l2cap_psm > 0).then_some(l2cap_psm as u16);

    let mut state = STATE.lock().unwrap();
    // Restart safety: a second nativeStart stops the old run first.
    stop_locked(&mut state);

    let rt = runtime();
    set_wifi_platform(Some(Arc::new(JniWifiPlatform {
        listener: listener.clone(),
    })));

    let mut rqs = RQS::new(
        Visibility::Visible,
        None,
        Some(PathBuf::from(&download_dir)),
        Some(device_name),
    );
    let message_sender = rqs.message_sender.clone();
    let event_rx = message_sender.subscribe();
    let (send_tx, _ble_rx) = match rt.block_on(rqs.run()) {
        Ok(pair) => pair,
        Err(e) => {
            error!("android_bridge: RQS run failed: {e}");
            set_wifi_platform(None);
            return None;
        }
    };
    let Some(advert) = rqs.receiver_advert(DeviceType::Phone as u8, psm) else {
        error!("android_bridge: no endpoint id after run");
        rt.block_on(rqs.stop());
        set_wifi_platform(None);
        return None;
    };
    let header_extended = build_advertisement_header(&advert, true, psm);
    let header_legacy = header_without_extended_bit(&header_extended);

    state.event_task = Some(rt.spawn(forward_events(event_rx, listener.clone())));

    state.endpoint_id = rqs.endpoint_id();
    state.tcp_port = rqs.tcp_port();
    state.advert = Some(advert.clone());
    state.message_sender = Some(message_sender);
    state.send_tx = Some(send_tx);
    state.listener = Some(listener);
    state.rqs = Some(rqs);

    info!(
        "android_bridge: started (tcp_port={:?}, advert={}B, psm={psm:?})",
        state.tcp_port,
        advert.len()
    );
    Some(vec![advert, header_extended, header_legacy])
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_openshare_android_bridge_NativeBridge_nativeStart(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_name: JString<'_>,
    download_dir: JString<'_>,
    l2cap_psm: i32,
    listener: JObject<'_>,
) -> jobject {
    init_logger();
    let result = guard("nativeStart", || {
        start(&mut env, &device_name, &download_dir, l2cap_psm, &listener)
    })
    .flatten();
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    let Some(parts) = result else {
        return std::ptr::null_mut();
    };
    // Array<ByteArray>: [fullAdvert, headerExtended, headerLegacy]
    let built = (|| -> Option<jobject> {
        let first = env.byte_array_from_slice(&parts[0]).ok()?;
        let byte_array_class = env.get_object_class(&first).ok()?;
        let array = env
            .new_object_array(3, byte_array_class, JObject::null())
            .ok()?;
        env.set_object_array_element(&array, 0, &first).ok()?;
        for (i, part) in parts.iter().enumerate().skip(1) {
            let element = env.byte_array_from_slice(part).ok()?;
            env.set_object_array_element(&array, i as i32, &element)
                .ok()?;
        }
        Some(array.as_raw())
    })();
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    built.unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_openshare_android_bridge_NativeBridge_nativeStop(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    init_logger();
    if tokio::runtime::Handle::try_current().is_ok() {
        // Called from a listener callback on a runtime worker: block_on
        // would panic there, so stop from a fresh thread instead.
        std::thread::spawn(|| {
            let mut state = STATE.lock().unwrap();
            stop_locked(&mut state);
        });
        return;
    }
    guard("nativeStop", || {
        let mut state = STATE.lock().unwrap();
        stop_locked(&mut state);
    });
}

fn send_action(id: &str, action: TransferAction) {
    let sender = STATE.lock().unwrap().message_sender.clone();
    if let Some(sender) = sender {
        let _ = sender.send(ChannelMessage {
            id: id.to_string(),
            msg: Message::Lib { action },
        });
    } else {
        warn!("android_bridge: action {action:?} for {id} with no run active");
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_openshare_android_bridge_NativeBridge_nativeConsent(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    id: JString<'_>,
    accept: jboolean,
) {
    init_logger();
    guard("nativeConsent", || {
        if let Some(id) = read_jstring(&mut env, &id) {
            send_action(
                &id,
                if accept != jni::sys::JNI_FALSE {
                    TransferAction::ConsentAccept
                } else {
                    TransferAction::ConsentDecline
                },
            );
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_openshare_android_bridge_NativeBridge_nativeCancel(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    id: JString<'_>,
) {
    init_logger();
    guard("nativeCancel", || {
        if let Some(id) = read_jstring(&mut env, &id) {
            send_action(&id, TransferAction::TransferCancel);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_openshare_android_bridge_NativeBridge_nativeWeaveStart(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    session_id: JString<'_>,
    mtu: i32,
) {
    init_logger();
    guard("nativeWeaveStart", || {
        let Some(session_id) = read_jstring(&mut env, &session_id) else {
            return;
        };
        let Some(snap) = session_snapshot() else {
            warn!("android_bridge: weave start {session_id} with no run active");
            return;
        };
        // `mtu` is the ATT MTU; a notification carries MTU-3 payload bytes.
        // Values <= 23 (the default MTU) floor at its 20-byte payload.
        let max_notify_payload = if mtu > 23 { (mtu - 3) as usize } else { 20 };
        let (pkt_tx, pkt_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (notify_tx, mut notify_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let rt = runtime();
        rt.spawn(crate::hdl::ble_proto::run_weave_session(
            pkt_rx,
            notify_tx,
            snap.message_sender,
            snap.tcp_port,
            snap.endpoint_id,
            session_id.clone(),
            max_notify_payload,
        ));
        let listener = snap.listener;
        let notify_session = session_id.clone();
        rt.spawn(async move {
            while let Some(packet) = notify_rx.recv().await {
                listener.on_weave_notify(&notify_session, &packet);
            }
        });
        // Replacing an existing session drops its sender, ending it.
        STATE
            .lock()
            .unwrap()
            .weave_sessions
            .insert(session_id, pkt_tx);
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_openshare_android_bridge_NativeBridge_nativeWeavePacket(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    session_id: JString<'_>,
    packet: JByteArray<'_>,
) {
    init_logger();
    guard("nativeWeavePacket", || {
        let Some(session_id) = read_jstring(&mut env, &session_id) else {
            return;
        };
        if packet.as_raw().is_null() {
            return;
        }
        let Ok(bytes) = env.convert_byte_array(&packet) else {
            return;
        };
        let tx = STATE
            .lock()
            .unwrap()
            .weave_sessions
            .get(&session_id)
            .cloned();
        match tx {
            Some(tx) => {
                let _ = tx.send(bytes);
            }
            None => warn!("android_bridge: weave packet for unknown session {session_id}"),
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_openshare_android_bridge_NativeBridge_nativeWeaveEnd(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    session_id: JString<'_>,
) {
    init_logger();
    guard("nativeWeaveEnd", || {
        if let Some(session_id) = read_jstring(&mut env, &session_id) {
            STATE.lock().unwrap().weave_sessions.remove(&session_id);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_openshare_android_bridge_NativeBridge_nativePipeStart(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    session_id: JString<'_>,
) {
    init_logger();
    guard("nativePipeStart", || {
        let Some(session_id) = read_jstring(&mut env, &session_id) else {
            return;
        };
        let Some(snap) = session_snapshot() else {
            warn!("android_bridge: pipe start {session_id} with no run active");
            return;
        };
        let (rust_side, kotlin_side) = tokio::io::duplex(64 * 1024);
        let (mut kotlin_rd, mut kotlin_wr) = tokio::io::split(kotlin_side);
        let (bytes_tx, mut bytes_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let closed_by_kotlin = Arc::new(AtomicBool::new(false));
        let rt = runtime();

        let advert = snap.advert;
        let serve_session = session_id.clone();
        rt.spawn(async move {
            if let Err(e) = crate::hdl::ble_proto::serve_l2cap_stream(
                rust_side,
                &advert,
                snap.message_sender,
                snap.tcp_port,
                serve_session,
            )
            .await
            {
                debug!("android_bridge: pipe session ended: {e}");
            }
        });
        // Kotlin -> Rust bytes.
        rt.spawn(async move {
            while let Some(bytes) = bytes_rx.recv().await {
                if kotlin_wr.write_all(&bytes).await.is_err() {
                    break;
                }
            }
            let _ = kotlin_wr.shutdown().await;
        });
        // Rust -> Kotlin bytes, then onPipeClosed (unless Kotlin ended it).
        let listener = snap.listener;
        let read_session = session_id.clone();
        let closed_flag = closed_by_kotlin.clone();
        rt.spawn(async move {
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                match kotlin_rd.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => listener.on_pipe_bytes(&read_session, &buf[..n]),
                }
            }
            if !closed_flag.load(Ordering::SeqCst) {
                listener.on_pipe_closed(&read_session);
            }
        });

        let mut state = STATE.lock().unwrap();
        if let Some(old) = state.pipe_sessions.insert(
            session_id,
            PipeSession {
                tx: bytes_tx,
                closed_by_kotlin,
            },
        ) {
            old.closed_by_kotlin.store(true, Ordering::SeqCst);
            drop(old.tx);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_openshare_android_bridge_NativeBridge_nativePipeBytes(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    session_id: JString<'_>,
    bytes: JByteArray<'_>,
) {
    init_logger();
    guard("nativePipeBytes", || {
        let Some(session_id) = read_jstring(&mut env, &session_id) else {
            return;
        };
        if bytes.as_raw().is_null() {
            return;
        }
        let Ok(data) = env.convert_byte_array(&bytes) else {
            return;
        };
        let tx = STATE
            .lock()
            .unwrap()
            .pipe_sessions
            .get(&session_id)
            .map(|pipe| pipe.tx.clone());
        match tx {
            Some(tx) => {
                let _ = tx.send(data);
            }
            None => warn!("android_bridge: pipe bytes for unknown session {session_id}"),
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_openshare_android_bridge_NativeBridge_nativePipeEnd(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    session_id: JString<'_>,
) {
    init_logger();
    guard("nativePipeEnd", || {
        if let Some(session_id) = read_jstring(&mut env, &session_id) {
            if let Some(pipe) = STATE.lock().unwrap().pipe_sessions.remove(&session_id) {
                pipe.closed_by_kotlin.store(true, Ordering::SeqCst);
                drop(pipe.tx);
            }
        }
    });
}
