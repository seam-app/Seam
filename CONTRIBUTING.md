# Contributing to Seam

Thank you for helping. This page explains how to report a problem and how to send a change.

## Reporting a bug

Open an [issue](https://github.com/seam-app/Seam/issues/new/choose) and include:

- the Seam version (Settings → Version) and the operating system of every computer in the Space;
- what you did, what you expected and what happened;
- whether the computers are on Wi-Fi or Ethernet.

Never post your join code, password or the contents of Seam's configuration folder. For security problems follow
[SECURITY.md](SECURITY.md) instead of opening a public issue.

## Sending a change

1. Fork the repository and create a branch.
2. Make the change. Keep it focused: one topic per pull request.
3. Run the checks below.
4. Open a pull request and describe what changed and how you tested it.

### Checks

```sh
# Tests. The two skipped tests install real input hooks and start the real clipboard watcher.
cargo test --workspace -- --test-threads=1 --skip capture_start_and_stop_lifecycle_without_grab --skip windows_clipboard_watcher_start_stop_lifecycle_without_touching_clipboard

cargo clippy --workspace --all-targets -- -D warnings
```

macOS code must compile for both Apple targets. On a Mac, or on any system with the targets installed:

```sh
cargo check -p seam-daemon --all-targets --features input-bench --target aarch64-apple-darwin --target x86_64-apple-darwin
```

To work on the interface without input hooks or networking:

```sh
cargo run -p seam-app --no-default-features --features mock-engine,custom-protocol
```

### Rules that every change must keep

- **Never trap the user.** Any failure must return the cursor and release held keys. `Ctrl+Alt+Shift+Esc` must
  always work.
- **Tests must not touch the real machine:** do not move, grab or hide the real cursor, write the real clipboard, or
  play or mute real audio. Use the mock backends.
- **The wire protocol is append-only.** Add new `Message` variants at the end, and raise `PROTOCOL_VERSION` when
  older versions could misbehave.
- **No secrets or personal data** in code, logs, tests or commits.
- A bug fix comes with a test that failed before the fix. A performance change comes with a before-and-after
  measurement.

[ARCHITECTURE.md](ARCHITECTURE.md) explains how the code is organised and where things live.

## Releases

Maintainers release by raising the version in `Cargo.toml`, `app/src-tauri/Cargo.toml` and
`app/src-tauri/tauri.conf.json`, adding a section to `CHANGELOG.md` and pushing a `v<version>` tag. The
[release workflow](.github/workflows/release.yml) builds and signs the installers, and running copies of Seam then
offer the update.

## License

By contributing you agree that your contribution is licensed under the [MIT License](LICENSE).
