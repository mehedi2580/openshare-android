# OpenShare for Android

Quick Share for Android phones that don't have it — especially China ROM
devices (Xiaomi/Redmi/Realme/Oppo China versions) that ship without Google
Play Services, where official Quick Share never appears.

OpenShare speaks the Quick Share protocol itself, so it can send and
receive files with normal Android phones, Samsung, Pixel, and Quick Share
for Windows — no Google account needed.

## Status

M1 receive path implemented 2026-12-17, awaiting on-device test.
See [SPEC.md](SPEC.md) for the plan and
[ARCHITECTURE.md](ARCHITECTURE.md) for the design.

- [x] Spec + architecture analysis
- [x] Android app scaffold (Kotlin + Jetpack Compose, minSdk 29, arm64-v8a)
- [x] M0: Rust protocol core compiles for aarch64-linux-android
      (`librqs_lib.so`, 2026-12-17)
- [~] M1: Receive a file from a normal Android phone — implemented
      (BLE advertise/GATT/L2CAP + mDNS + Wi-Fi bandwidth upgrade,
      consent/PIN UI, save to Download/OpenShare); not yet verified
      end-to-end on real phones
- [ ] M2: Send a file to a normal Android phone
- [ ] M3: Polish (share-sheet target, history, foreground service)
- [ ] M4: Release APK / F-Droid

## How it works

- **Protocol core:** Rust, based on
  [ignotusbucius/open-quickshare](https://github.com/ignotusbucius/open-quickshare)
  (`core_lib` / `rqs_lib`), which implements the Quick Share protocol
  (BLE discovery/handshake, bandwidth upgrade to Wi-Fi LAN / Wi-Fi Direct).
- **Radios:** Android BLE (advertise/scan/GATT/L2CAP) and Wi-Fi Direct are
  implemented in Kotlin and bridged to the Rust core — the upstream Linux
  transports (BlueZ/bluer, NetworkManager) don't exist on Android.
- **Visibility:** "Everyone" mode only. Contacts/Your-devices modes need
  Google account certificates and are impossible for third parties.

### Why Rust core + Kotlin radios (not pure Kotlin)?

The Kotlin transport work is identical either way. A pure-Kotlin rewrite
would mean re-deriving ~5,200 lines of interop-tuned protocol state
machines (bandwidth-upgrade drain, Windows role negotiation, LAN
preference) and losing upstream fixes, with no licensing benefit.
Full trade-off analysis in [ARCHITECTURE.md](ARCHITECTURE.md).

## Building

Toolchain lives outside the repo (JDK 17, Android SDK/NDK, Rust). In the
dev VM everything is under `~/workspace/toolchain`; `env.sh` wires it up:

```sh
source env.sh
cd app && gradle assembleDebug
```

## License

GPL-3.0. This project is based on
[ignotusbucius/open-quickshare](https://github.com/ignotusbucius/open-quickshare)
(GPL-3.0), itself based on rquickshare by Martichou. "Quick Share" is a
trademark of Google; this project is not affiliated with Google.
