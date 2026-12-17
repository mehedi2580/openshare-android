# Open QuickShare for Android — Spec v0.1

Date: 2026-12-17
Status: Approved 2026-12-17; M0 scaffold done (see milestones)

## Problem

China ROM phones (Xiaomi/Redmi/Realme/Oppo China versions) ship without
Google Play Services, so official Quick Share does not exist on them.
Even when the ROM has a "Google basic services" toggle, Quick Share often
never appears. Users are stuck with brand-locked sharing (Mi Share, Oppo
Share) that only works between same-brand phones.

## Idea

An Android app that speaks the Quick Share protocol itself, based on the
open-source `ignotusbucius/open-quickshare` Rust core (GPL-3.0), so a
China ROM phone can send/receive files with any normal Android phone,
Samsung, Pixel, or Quick Share for Windows — no Google account needed.

## Target users

- China ROM phone owners (primary)
- Any Android user whose ROM lacks official Quick Share
- Secondary: users who want Quick Share without a Google account

## Core features (MVP)

1. **Receive mode** — app open / toggle on: advertise over BLE as a
   Quick Share receiver ("Everyone" visibility), show incoming request
   with PIN, accept/reject, save files to Download folder.
2. **Send mode** — pick files (or share from other apps via share sheet),
   discover nearby receivers over BLE, show device list, connect,
   PIN confirm, transfer.
3. **Transport ladder** (from open-quickshare core):
   - Same Wi-Fi network: Wi-Fi LAN transfer
   - No shared network: Wi-Fi Direct group / hotspot
   - Small payloads: BLE only
4. **Progress UI** — speed, percentage, cancel; transfer history list.
5. **Device name** — user can set the name other phones see.

## Explicit non-goals (v1)

- "Contacts" / "Your devices" visibility (needs Google account
  certificates; impossible for third parties)
- System share-sheet integration as the default Quick Share target
  (Android does not allow replacing it; app appears as a normal
  share target instead)
- Background always-on receiving like official Quick Share
  (Android battery/background limits; receive while app open or via
  foreground service toggle)
- iOS support

## Technical plan

- **Core:** port `core_lib` (Rust) from open-quickshare to Android via
  JNI / UniFFI, built with cargo-ndk for arm64-v8a (+ armeabi-v7a later).
- **UI:** Kotlin + Jetpack Compose, single-activity, Material 3.
- **Permissions:** Bluetooth (scan/connect/advertise), Nearby Wi-Fi
  devices / Location (Wi-Fi Direct on older Android), Notifications,
  foreground service for transfers.
- **Min Android:** 10 (API 29) target; test on Android 13 MIUI first
  (user's POCO F4), then China ROM devices.
- **License:** GPL-3.0 (inherited from core_lib) — app must be open
  source; publish on GitHub, distribute APK + F-Droid later.

## Risks / hard parts

1. BLE advertising/scanning behaviour differs per brand ROM
   (MIUI/HyperOS, ColorOS background restrictions).
2. Wi-Fi Direct group creation needs location permission on some
   versions and fails silently on some ROMs.
3. Samsung's modified Quick Share (RFCOMM path) may need extra work.
4. Foreground service + battery optimisation prompts per brand.
5. Protocol changes by Google could break interop (core_lib tracks it).

## Milestones

1. **M0 — Proof:** core_lib compiles for Android; BLE advertisement
   visible to a Pixel/Samsung Quick Share sender.
   - 2026-12-17: DONE (compile half). Upstream core_lib fails only on
     `sys_metrics` (`libc::getloadavg` missing on Android). Fork at
     `rust/rqs_lib` drops sys_metrics (hostname stub) and builds clean
     for aarch64-linux-android (`librqs_lib.so`, debug 30 MB).
   - Android scaffold at `app/` (Compose, Receive/Send screens,
     permissions, foreground-service stub, bridge interfaces).
   - Debug APK: NOT built in dev VM — sandbox blocks Java TCP
     ("Other TCP connections is turned off"), so Gradle cannot reach
     Maven/Google repos or its own daemon socket. Build on a normal
     machine / CI instead. BLE advertisement proof still pending a
     real device.
2. **M1 — Receive:** accept a file from a normal Android phone over
   Wi-Fi LAN, then over Wi-Fi Direct (no shared network).
   - 2026-12-17: IMPLEMENTED, awaiting on-device test (no second phone in
     the dev environment — end-to-end transfer is NOT yet verified).
     - Rust: pure BLE protocol extracted to `hdl/ble_proto.rs` (advert
       encode/header, weave session, L2CAP dialects); `MigratableStream`
       and inbound bandwidth-upgrade (BWU) ungated from Linux; Wi-Fi
       join/host behind a `WifiPlatform` trait (`hdl/wifi_platform.rs`);
       hand-written JNI bridge (`src/android_bridge.rs`, jni 0.21) —
       UniFFI was dropped for M1 to avoid codegen in CI; contract in
       `app/.../bridge/NativeBridge.kt`.
     - Kotlin: dual BLE advertising (extended full advert + legacy
       header, fallbacks), GATT server (slot-0 + weave), L2CAP CoC
       listener, Wi-Fi join via `WifiNetworkSpecifier` (system dialog),
       host via local-only hotspot, mDNS via Rust `mdns-sd` +
       MulticastLock, consent dialog with PIN, progress, publish to
       `Download/OpenShare` via MediaStore, history.
     - Paths, in order the sender may pick: mDNS+TCP on shared Wi-Fi;
       BLE (GATT weave or L2CAP) then BWU to Wi-Fi LAN; BLE then role
       switch (sender hosts hotspot, we join) or our local-only hotspot.
       Small payloads may stay on BLE.
     - Known gaps: send side (M2) still stub; outbound Wi-Fi upgrade
       still Linux-gated in Rust; Samsung RFCOMM path not implemented;
       `releaseWifi` is undifferentiated (single transfer at a time);
       MTU changes after CCCD enable are not re-reported to Rust.
     - Test (user, POCO F4 + second Android phone): install CI APK,
       grant permissions, Receive tab -> turn "Visible" ON (status should
       show advertising mode), on the other phone share a file via Quick
       Share — this phone should appear by its device name; select it,
       PIN dialog appears here, Accept, file lands in Download/OpenShare.
       Try first with both phones on the same Wi-Fi, then with Wi-Fi off
       on both (BLE + hotspot path; a system "connect to network" dialog
       may appear here — approve it).
3. **M2 — Send:** discover + send to a normal Android phone.
4. **M3 — Polish:** share-sheet target, history, device name,
   foreground service, brand-specific battery guides.
5. **M4 — Release:** GitHub release APK, README, F-Droid submission.

## Open questions for user

- App name? (cannot use "Quick Share" trademark prominently;
  e.g. "OpenShare", "QuickSend", "NearbyShare CN")
- Receive-first or send-first for MVP demo?
- Test device: only POCO F4 (global), or access to a China ROM phone?
