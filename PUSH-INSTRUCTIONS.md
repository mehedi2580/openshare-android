# Push instructions (repo not created yet)

Creating the public GitHub repo `mehedi2580/openshare-android` needs the
user's approval card. The 2026-12-17 attempt timed out unanswered, so the
repo was NOT created and nothing was pushed.

Once approved, from the main agent:

1. Create repo:
   `/opt/hatch/bin/github call-tool --name create_repository --account a0f4868d0ef049098c711a44efb22932 --arguments-json '{"name":"openshare-android","description":"Quick Share for Android phones without Google services (China ROM) - Rust protocol core + Kotlin BLE/Wi-Fi Direct. GPL-3.0.","private":false}'`
   (If this returns 403 — it has before — user creates the empty public
   repo manually at github.com/new named `openshare-android`.)
2. Push text files (93 files; excludes upstream/, toolchain, *.so,
   target/, build outputs — see .gitignore):
   build a NUL-delimited paths file from the tree, then
   `/opt/hatch/bin/github push-files --account a0f4868d0ef049098c711a44efb22932 --owner mehedi2580 --repo openshare-android --branch main --message "M0: spec, architecture, Android scaffold, Rust core fork compiling for aarch64" --source-dir ~/workspace/quickshare-android --paths-file <paths>`
3. Expected URL: https://github.com/mehedi2580/openshare-android
4. CI: `.github/workflows/android.yml` is ready locally (JDK 17, Android
   SDK/NDK r27, protoc, Rust + cargo-ndk build of the core into jniLibs,
   Gradle 8.7 `assembleDebug`, APK uploaded as the `openshare-debug-apk`
   artifact). It CANNOT go through `push-files` — the GitHub connector
   has no Workflows permission — so exclude `.github/` from the paths
   file and add the workflow afterwards via the GitHub web UI
   (Add file > Create new file > `.github/workflows/android.yml`, paste
   contents) or a browser upload. Until that file lands on GitHub, no
   CI APK will build; the dev VM cannot build the APK itself (sandbox
   blocks Java TCP, so Gradle cannot reach Maven/Google repos).
