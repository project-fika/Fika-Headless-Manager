# FikaHeadlessManager

Cross-platform (Windows & Linux) Rust rewrite of the Fika Headless Manager for SPT / Fika.

## Features

- **Zero runtime dependencies**: Single standalone native binary for Windows (`win-x64`) and Linux (`linux-x64`).
- **Automatic client patching**: Restores `.spt-bak` backups and applies HDiffPatch `.delta` patches atomically via temporary files.
- **Bundle sync & integrity verification**: Downloads missing mod bundles concurrently (up to 8 parallel downloads, 3 retries per bundle) with post-download byte-size and CRC32 verification before committing to cache.
- **Server wait & crash-loop backoff**: Automatically waits and retries with exponential backoff if `SPT.Server` is still starting up, and applies crash-loop backoff if the headless client exits repeatedly within 10 seconds.
- **Linux Wine / Proton support**: Auto-detects `wine64` / `wine` in `PATH` on Linux, or lets you specify a custom runner (e.g. Proton) via `HeadlessConfig.json` or `--runner`.
- **Interactive setup wizard**: If `HeadlessConfig.json` is missing in an interactive terminal, guides you through creating it.
- **Clean shutdown handling**: Handles `Ctrl+C` / `Ctrl+Break` (Windows) and `SIGINT` / `SIGTERM` / `SIGHUP` (Linux), cleanly terminating the game process tree (using a Windows Job Object on Windows) without restarting.

## Usage

Run `FikaHeadlessManager` from your SPT install folder (containing `EscapeFromTarkov.exe` and `BepInEx/plugins/Fika/Fika.Headless.dll`):

```bash
# Normal mode: patch, sync bundles, and run/restart the headless client
./FikaHeadlessManager

# Prepare only: patch the client and sync bundles, then exit
./FikaHeadlessManager --prepare

# Linux with a custom runner (e.g. Proton)
./FikaHeadlessManager --runner "/path/to/proton run"
```

## Configuration (`HeadlessConfig.json`)

```json
{
  "ProfileId": "your-headless-profile-id",
  "BackendUrl": "https://127.0.0.1:6969",
  "StartMinimized": false,
  "ExtraLogging": false,
  "Title": "Dedicated 1",
  "Runner": "wine64",
  "RunnerArgs": []
}
```

- `Runner` and `RunnerArgs` are optional (used on Linux to override `wine64`/`wine` auto-detection, e.g. `"Runner": "/path/to/proton"`, `"RunnerArgs": ["run"]`).
- Both PascalCase and camelCase JSON keys are accepted.

## Building from Source

```bash
cargo build --release
cargo test
```
