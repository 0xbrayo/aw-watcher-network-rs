# aw-watcher-network-rs

[![CI](https://github.com/0xbrayo/aw-watcher-network-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/0xbrayo/aw-watcher-network-rs/actions/workflows/ci.yml)

A comprehensive network monitoring watcher for [ActivityWatch](https://activitywatch.net/). This watcher tracks your network connectivity status, reporting whether your device is online or offline, and scans for available Wi-Fi networks in your vicinity and identifies your currently connected network on Windows, macOS, and GNU/Linux. It creates separate, well-organized buckets with the hostname appended to distinguish between multiple devices.

## Features

* Monitors network connectivity by checking connection to major DNS servers
* Reports online/offline status to ActivityWatch
* Keeps recording while the ActivityWatch server is down: events are queued on disk and delivered once it is back
* Scans and reports available Wi-Fi networks in your area
* Identifies and displays your currently connected Wi-Fi network
* Configurable polling intervals for both network checks and Wi-Fi scans
* Device-specific buckets with hostname in bucket ID
* Optional geolocation tracking via CoreLocation on macOS, with configurable accuracy and coordinate precision (opt-in, off by default)
* Handles Wi-Fi state (turns on if off, then returns to previous state) on supported platforms
* Cross-platform support with native command integration (Windows, macOS, GNU/Linux)
* Minimizes system impact by managing Wi-Fi resources efficiently

## Installation

### From Source

1. Clone the repository
2. Build the project with Cargo:

   ```bash
   cargo build --release
   ```
3. The binary will be available at `target/release/aw-watcher-network-rs`
4. You can install the binary to your PATH with `cargo install --path .`

## Configuration

The watcher can be configured using a TOML configuration file located at:

- Linux/macOS: `~/.config/activitywatch/aw-watcher-network/config.toml`
- Windows: `%APPDATA%\activitywatch\aw-watcher-network\config.toml`

If this file doesn't exist when the watcher starts, it will be created automatically with default values. You can modify this file at any time, and changes will be applied the next time the watcher starts.

### Configuration Options

| Option                | Description                                                                                       | Default            | Platform |
| --------------------- | ------------------------------------------------------------------------------------------------- | ------------------ | -------- |
| `polling_interval`    | How often to check network status (in seconds)                                                      | `5`                | All      |
| `wifi_scan_interval`  | How often to scan for Wi-Fi networks (in seconds)                                                   | `300`              | All      |
| `track_location`      | Record the device's geographic position alongside each Wi-Fi scan                                   | `false`            | macOS    |
| `location_accuracy`   | Accuracy to request: `best`, `ten_meters`, `hundred_meters`, `kilometer`, `three_kilometers`        | `"hundred_meters"` | macOS    |
| `location_precision`  | Decimal places kept on stored coordinates (4 ≈ 11m, 3 ≈ 110m, 2 ≈ 1.1km)                            | `4`                | macOS    |
| `reverse_geocode`     | Resolve coordinates to a place name (sends the coordinates to Apple)                                | `true`             | macOS    |

### Example Configuration

```toml
# Configuration for aw-watcher-network-rs

# Polling interval in seconds
polling_interval = 10

# Wi-Fi scanning interval in seconds (5 minutes)
# Higher values reduce system resource usage, lower values provide more frequent updates
wifi_scan_interval = 300

# Location tracking (macOS only, off by default)
track_location = false
location_accuracy = "hundred_meters"
location_precision = 4
reverse_geocode = true
```

### Server Connection

The server address is read from `aw-client.toml`, the file shared with the other ActivityWatch watchers (in the `aw-client` directory of the ActivityWatch config directory). Without it, the watcher uses `127.0.0.1:5600`. Command-line flags take precedence:

| Flag                | Description                                                                                   |
| ------------------- | --------------------------------------------------------------------------------------------- |
| `--host <HOST>`     | Server hostname                                                                               |
| `--port <PORT>`     | Server port                                                                                   |
| `--testing`         | Use the testing server (`[server-testing]` in `aw-client.toml`, port `5666` by default)       |
| `--protocol <http\|https>` | Use `https` for a server behind a TLS proxy (default `http`)                           |
| `--api-key <KEY>`   | API key, if the server requires one. Prefer the `AW_API_KEY` environment variable, since flags are visible to other processes |

For a server on the same computer, the API key is picked up from the `aw-server-rust` config automatically. The config is the one of the current ActivityWatch profile: `AW_PROFILE` (which aw-tauri sets for the watchers it starts), or `testing` with `--testing`.

`commit_interval` in `aw-client.toml` sets how many seconds of identical connectivity heartbeats are merged before being sent (default `10`).

## Usage

Simply run the executable:

macOS and Linux:

```bash
./aw-watcher-network-rs
```

Windows:

```powershell
.\aw-watcher-network-rs.exe
```

The watcher will start sending network connectivity events to your ActivityWatch server. If the server isn't running yet, or goes away later, events are stored on disk and sent when it is reachable. Only one watcher can run per server. Events are stored in the following buckets:

- `aw-watcher-network_<hostname>` - Contains online/offline connectivity status
- `aw-watcher-wifi_<hostname>` - Contains available Wi-Fi networks and signal information
- `aw-watcher-location_<hostname>` - Contains position fixes (only created when `track_location` is enabled)

This separation allows for better organization, independent querying, and enhanced visualization of different types of network data in the ActivityWatch dashboard.

## How It Works

### Network Connectivity

The watcher attempts to establish TCP connections to several reliable DNS servers to determine if your device has internet connectivity. It sends heartbeat events to ActivityWatch with either "online" or "offline" status.

### Wi-Fi Scanning

The watcher periodically scans for available Wi-Fi networks and identifies your currently connected network using platform-specific native commands:

- **macOS**: Uses `networksetup` to manage Wi-Fi power state and `system_profiler SPAirPortDataType` to scan for networks and identify the connected network, ensuring compatibility with all macOS versions
- **Linux**: Primarily uses `nmcli` (NetworkManager) with fallback to `iwlist` for broader compatibility across different Linux distributions
- **Windows**: Uses `netsh wlan show interfaces` to identify the connected network, and `netsh wlan show networks` to scan for available Wi-Fi networks

If Wi-Fi is disabled, the watcher will:

1. Detect the disabled state
2. Temporarily enable the Wi-Fi interface
3. Perform the scan (with appropriate timeouts)
4. Return the Wi-Fi to its original disabled state

This approach ensures accurate network discovery without permanently altering user-configured Wi-Fi settings or causing unexpected battery drain.

The scan results are sent to ActivityWatch as structured events containing:

- A complete list of all available network SSIDs
- The currently connected Wi-Fi network name as the event title, or "Not connected" if not connected to any network
- Proper deduplication of networks that appear multiple times

Each scan runs in a separate thread from the main connectivity checker, ensuring that long-running scans don't block or interfere with basic connectivity reporting.

### Location Tracking (macOS)

Location tracking is **opt-in and disabled by default**. Set `track_location = true` to enable it.

On macOS 14+, reading Wi-Fi SSIDs already requires Location Services authorization, so the watcher ships a small signed Swift helper (`aw-wifi-helper.app`, built from `src/wifi_helper/main.swift` by `build.rs`) that holds a `CLLocationManager`. With `track_location` enabled, that same helper also takes a one-shot CoreLocation fix (`requestLocation()`) during each Wi-Fi scan — one helper invocation gets both, so enabling location adds no extra wake-ups.

Fixes are written to `aw-watcher-location_<hostname>` on the `wifi_scan_interval` cadence, with these fields:

- `title` - the place name, or the coordinates when reverse geocoding is off or unavailable
- `latitude` / `longitude` - rounded to `location_precision` decimal places
- `place` - e.g. `"Nakuru, Kenya"` (only when `reverse_geocode` is enabled)
- `country`

Coordinates are rounded before being stored, for two reasons: raw fixes jitter by a few meters even when the device is stationary, and identical consecutive event data lets ActivityWatch merge heartbeats into a single long event rather than one event per scan. Raw horizontal accuracy is logged to stdout but deliberately kept out of the event data, since it changes on every fix and would break that merging.

Notes on privacy and cost:

- Nothing is sent anywhere except your ActivityWatch server (local unless you configure another one), with one exception: `reverse_geocode = true` passes the coordinates to Apple's geocoding service to resolve a place name. Set it to `false` to keep fixes entirely local.
- `location_accuracy` controls how hard CoreLocation works for a fix. Coarser settings (`kilometer`, `three_kilometers`) are cheaper on battery and reveal less; `best` engages the highest-precision sources available.
- If you granted macOS "approximate location" rather than precise, fixes are accurate to roughly 5km and the helper reports `accuracy_authorization: "reduced"`.
- On other platforms `track_location` is ignored, and the watcher warns on startup if you enable it there.

## Troubleshooting

### Wi-Fi Scanning Issues

If you encounter issues with Wi-Fi scanning:

- Ensure you have the appropriate permissions to manage network interfaces
- On Linux, make sure either NetworkManager (`nmcli`) or Wireless Tools (`iwlist`) is installed
- On macOS, no additional software is required as the implementation uses built-in system tools
- On Windows, Wi-Fi scanning uses the `netsh` command which has been part of Windows since Windows Vista. No additional software should not be required.

### Location Issues on macOS

If `track_location` is enabled but no fixes appear:

- Check that ActivityWatch/`aw-wifi-helper` is allowed under System Settings → Privacy & Security → Location Services. The same grant powers SSID scanning, so if network names are showing up as empty, this is the cause.
- The helper needs a stable code-signing identity for macOS to persist that grant across rebuilds. `build.rs` warns when it can't find one and falls back to ad-hoc signing, which makes macOS revoke the authorization on every rebuild — create a self-signed "Code Signing" certificate named `aw-wifi-helper` in Keychain Access to fix this.
- Reverse geocoding is rate-limited by Apple. At the default 5-minute scan interval this is not a problem, but very short `wifi_scan_interval` values will start dropping place names (coordinates are still recorded).
- Run the helper by hand to see what it reports: `open -W -F <path-to>/aw-wifi-helper.app --args /tmp/out.json --location && cat /tmp/out.json`

## Contributing

Contributions are welcome! Feel free to submit issues or pull requests to improve functionality.

## License

This project is available under the MIT License.
