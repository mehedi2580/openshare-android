# Push instructions

Repo: https://github.com/mehedi2580/openshare-android (created 2026-12-17,
public, GPL-3.0). CI workflow `.github/workflows/android.yml` is live on
GitHub (uploaded via web UI — the connector has no Workflows permission)
and builds the debug APK (`openshare-debug-apk` artifact) on every push
to main. First green run: 50103919768.

Push text files from the dev VM (excludes upstream/, toolchain, *.so,
target/, .github/ — see .gitignore):

```sh
cd ~/workspace/quickshare-android
find . -type f -not -path './upstream/*' -not -path './.github/*' \
  -not -path '*/target/*' -not -path '*/build/*' -not -path './app/.gradle/*' \
  -not -name '*.so' -not -name '*.a' -not -name '*.apk' \
  -not -name 'local.properties' -not -path '*/jniLibs/*' \
  | sed 's|^\./||' | sort | tr '\n' '\0' > /tmp/openshare-paths0.bin
/opt/hatch/bin/github push-files \
  --account a0f4868d0ef049098c711a44efb22932 \
  --owner mehedi2580 --repo openshare-android --branch main \
  --message "<msg>" --source-dir ~/workspace/quickshare-android \
  --paths-file /tmp/openshare-paths0.bin
```

Notes:
- `push-files` cannot delete files; use the GitHub web UI or the MCP
  `delete_file` tool for removals.
- Workflow changes (`.github/**`) must go through the GitHub web UI.
- The dev VM cannot run Gradle (sandbox blocks Java TCP); APK builds
  happen only in CI. Rust checks locally:
  `source env.sh && cargo check --manifest-path rust/rqs_lib/Cargo.toml --lib --no-default-features --target aarch64-linux-android`
