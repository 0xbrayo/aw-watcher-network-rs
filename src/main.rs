mod server;

use aw_client_rust::single_instance::SingleInstanceError;
use aw_models::Event;
use chrono::{TimeDelta, Utc};
use clap::Parser;
use config::{Config, ConfigError, File};
use dirs::config_dir;
use hostname::get as get_hostname;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use server::{Cli, Server};
use std::collections::HashSet;
use std::fs::{create_dir_all, write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::Command;
#[cfg(all(target_os = "macos", feature = "macos-wifi-helper"))]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

/// Configuration structure for aw-watcher-network
#[derive(Debug, Serialize, Deserialize)]
struct AppConfig {
    /// Polling interval in seconds
    #[serde(default = "default_polling_interval")]
    polling_interval: u64,

    /// Wi-Fi SSID scanning interval in seconds
    #[serde(default = "default_wifi_scan_interval")]
    wifi_scan_interval: u64,

    /// Record the device's geographic position (macOS only, opt-in).
    /// Fixes are taken on the Wi-Fi scan interval and stored in their own bucket.
    #[serde(default)]
    track_location: bool,

    /// CoreLocation accuracy to request:
    /// best | ten_meters | hundred_meters | kilometer | three_kilometers.
    /// Coarser settings are cheaper on battery and reveal less.
    #[serde(default = "default_location_accuracy")]
    location_accuracy: String,

    /// Decimal places to keep on stored coordinates. Fewer places both coarsen the
    /// data and let a stationary device's heartbeats merge into one event instead
    /// of one per scan. 4 ≈ 11m, 3 ≈ 110m, 2 ≈ 1.1km.
    #[serde(default = "default_location_precision")]
    location_precision: u32,

    /// Resolve coordinates to a place name via CoreLocation's geocoder.
    /// This sends the coordinates to Apple; set to false to keep fixes local.
    #[serde(default = "default_reverse_geocode")]
    reverse_geocode: bool,
}

fn default_polling_interval() -> u64 {
    5
}

fn default_wifi_scan_interval() -> u64 {
    300 // 5 minutes
}

fn default_location_accuracy() -> String {
    "hundred_meters".to_string()
}

fn default_location_precision() -> u32 {
    4
}

fn default_reverse_geocode() -> bool {
    true
}

impl AppConfig {
    fn new() -> Result<Self, ConfigError> {
        let default_config = Self {
            polling_interval: default_polling_interval(),
            wifi_scan_interval: default_wifi_scan_interval(),
            track_location: false,
            location_accuracy: default_location_accuracy(),
            location_precision: default_location_precision(),
            reverse_geocode: default_reverse_geocode(),
        };

        // Get the configuration directory
        let config_path = if let Some(config_dir) = config_dir() {
            let aw_config_dir = config_dir.join("activitywatch").join("aw-watcher-network");

            // Create the directory if it doesn't exist
            create_dir_all(&aw_config_dir).ok();

            let config_file = aw_config_dir.join("config.toml");

            // If the config file doesn't exist, create it with default values
            if !config_file.exists() {
                let default_config_str = toml::to_string_pretty(&default_config).unwrap();
                write(&config_file, default_config_str).ok();
            }

            Some(config_file)
        } else {
            None
        };

        // Build configuration
        let mut builder = Config::builder();

        // Add the config file if it exists
        if let Some(path) = config_path
            && path.exists()
        {
            builder = builder.add_source(File::from(path));
        }

        // Build and deserialize the configuration
        match builder.build()?.try_deserialize() {
            Ok(config) => Ok(config),
            Err(_) => Ok(default_config),
        }
    }
}

/// What to ask the platform helper for when it takes a Wi-Fi scan.
/// The fields are only read by the macOS helper path; elsewhere they're inert.
#[cfg_attr(
    not(all(target_os = "macos", feature = "macos-wifi-helper")),
    allow(dead_code)
)]
#[derive(Debug, Clone)]
struct LocationOptions {
    enabled: bool,
    accuracy: String,
    reverse_geocode: bool,
}

impl LocationOptions {
    fn disabled() -> Self {
        Self {
            enabled: false,
            accuracy: default_location_accuracy(),
            reverse_geocode: false,
        }
    }
}

/// A single position fix, as reported by the platform's location service.
#[derive(Debug, Clone)]
struct LocationFix {
    latitude: f64,
    longitude: f64,
    /// Horizontal accuracy in meters, when the platform reports one.
    accuracy: Option<f64>,
    /// Human-readable place name, when reverse geocoding succeeded.
    place: Option<String>,
    country: Option<String>,
}

impl LocationFix {
    /// Round coordinates to `precision` decimal places. Raw fixes jitter by a few
    /// meters even when the device is still, which would defeat heartbeat merging
    /// and store a needlessly precise trail.
    fn rounded(&self, precision: u32) -> (f64, f64) {
        let factor = 10_f64.powi(precision as i32);
        (
            (self.latitude * factor).round() / factor,
            (self.longitude * factor).round() / factor,
        )
    }
}

/// Result of one Wi-Fi scan, plus the location fix taken alongside it (macOS only).
#[derive(Debug, Clone)]
struct WifiScan {
    connected: Option<String>,
    networks: Vec<String>,
    location: Option<LocationFix>,
}

impl WifiScan {
    fn from_networks((connected, networks): (Option<String>, Vec<String>)) -> Self {
        Self {
            connected,
            networks,
            location: None,
        }
    }
}

fn main() {
    let cli = Cli::parse();

    // The client reports delivery problems (rejected heartbeats, server errors) via `log`
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();

    // Load configuration
    let config = match AppConfig::new() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("Error loading configuration: {}", e);

            AppConfig {
                polling_interval: default_polling_interval(),
                wifi_scan_interval: default_wifi_scan_interval(),
                track_location: false,
                location_accuracy: default_location_accuracy(),
                location_precision: default_location_precision(),
                reverse_geocode: default_reverse_geocode(),
            }
        }
    };

    let polling_interval = config.polling_interval;

    // Get hostname and create bucket ID with hostname appended
    let hostname = match get_hostname() {
        Ok(name) => name.to_string_lossy().into_owned(),
        Err(_) => "unknown-host".to_string(),
    };

    let bucket_id = format!("aw-watcher-network_{}", hostname);
    let wifi_bucket_id = format!("aw-watcher-wifi_{}", hostname);
    let location_bucket_id = format!("aw-watcher-location_{}", hostname);
    let event_type = "network-status";
    let wifi_event_type = "wifi-status";
    let location_event_type = "location";

    // Location is served by the macOS CoreLocation helper; there's no equivalent
    // backend on the other platforms yet.
    let track_location = config.track_location && location_supported();
    if config.track_location && !track_location {
        eprintln!(
            "Warning: track_location is enabled but location tracking is only available on macOS with the `macos-wifi-helper` feature — ignoring"
        );
    }

    println!(
        "Starting aw-watcher-network-rs with polling interval of {} seconds",
        polling_interval
    );
    println!(
        "Wi-Fi SSID scanning interval: {} seconds",
        config.wifi_scan_interval
    );
    println!("Using bucket ID: {}", bucket_id);
    println!("Using Wi-Fi bucket ID: {}", wifi_bucket_id);
    if track_location {
        println!(
            "Location tracking enabled ({} accuracy, {} decimal places, reverse geocoding {})",
            config.location_accuracy,
            config.location_precision,
            if config.reverse_geocode { "on" } else { "off" }
        );
        println!("Using location bucket ID: {}", location_bucket_id);
    }

    // One connection for all threads: the client allows a single instance per server
    let server = match Server::connect(cli) {
        Ok(server) => Arc::new(server),
        Err(e) => {
            match e.downcast_ref::<SingleInstanceError>() {
                Some(SingleInstanceError::AlreadyRunning) => {
                    eprintln!("aw-watcher-network is already running for this server, exiting")
                }
                _ => eprintln!("Error setting up the ActivityWatch client: {}", e),
            }
            std::process::exit(1);
        }
    };
    println!("Sending events to {}", server.url());

    server.register_bucket(&bucket_id, event_type);
    server.register_bucket(&wifi_bucket_id, wifi_event_type);
    if track_location {
        server.register_bucket(&location_bucket_id, location_event_type);
    }

    // Don't lose the heartbeats still being merged when asked to stop (Ctrl-C, SIGTERM)
    let shutdown_server = Arc::clone(&server);
    if let Err(e) = ctrlc::set_handler(move || {
        shutdown_server.shutdown();
        std::process::exit(0);
    }) {
        eprintln!("Warning: could not install the shutdown handler: {}", e);
    }

    // Start Wi-Fi SSID scanning thread on supported platforms
    {
        let wifi_scan_interval = config.wifi_scan_interval;
        let wifi_server = Arc::clone(&server);
        let wifi_bucket = wifi_bucket_id.clone();

        let current_ssids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        // Uncomment this line if you need to access SSIDs from the main thread
        // let ssids_for_main = Arc::clone(&current_ssids);

        // The location fix piggybacks on the Wi-Fi scan (one helper invocation
        // gets both), so it's reported from the same thread on the same interval.
        let location_bucket = track_location.then(|| location_bucket_id.clone());
        let location_opts = if track_location {
            LocationOptions {
                enabled: true,
                accuracy: config.location_accuracy.clone(),
                reverse_geocode: config.reverse_geocode,
            }
        } else {
            LocationOptions::disabled()
        };
        let location_precision = config.location_precision;

        thread::spawn(move || {
            wifi_ssid_watcher(
                wifi_scan_interval,
                wifi_server,
                wifi_bucket,
                current_ssids,
                location_opts,
                location_precision,
                location_bucket,
            );
        });
    }

    // Main loop to check network status periodically
    loop {
        // Record the start time of this iteration
        let loop_start = Instant::now();

        let status = check_network_connectivity();
        // Create and send event
        let mut data_map = Map::new();
        data_map.insert(
            "title".to_string(),
            Value::String(if status {
                // the extra space serves a purpose in the coloring in the timeline view.
                "online ".to_string()
            } else {
                "offline".to_string()
            }),
        );

        let event = Event {
            id: None,
            timestamp: Utc::now(),
            duration: TimeDelta::seconds(polling_interval as i64),
            data: data_map,
        };

        match server.heartbeat(&bucket_id, &event, polling_interval) {
            Ok(_) => (),
            Err(e) => eprintln!("Error queueing heartbeat: {}", e),
        }

        // Calculate how much time has elapsed in this iteration
        let elapsed = loop_start.elapsed();

        // Calculate the time to sleep to maintain consistent intervals
        if elapsed < Duration::from_secs(polling_interval) {
            let sleep_time = Duration::from_secs(polling_interval) - elapsed;
            sleep(sleep_time);
        } else {
            // If operations took longer than polling_interval, don't sleep
            // but log a warning about the missed interval
            eprintln!(
                "Warning: Operations took longer than polling interval ({:?} > {}s)",
                elapsed, polling_interval
            );
        }
    }
}

/// Check network connectivity by attempting to establish TCP connections to reliable DNS servers
fn check_network_connectivity() -> bool {
    // List of reliable DNS servers to check connectivity against
    let targets = [
        "1.1.1.1:53", // Cloudflare DNS
        "8.8.8.8:53", // Google DNS
        "9.9.9.9:53", // Quad9 DNS
    ];

    for target in targets {
        // Parse the address and attempt to establish a connection
        if let Ok(mut addrs) = target.to_socket_addrs()
            && let Some(addr) = addrs.next()
            && TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_ok()
        {
            return true;
        }
    }
    false
}

/// Function to watch for Wi-Fi SSIDs in a separate thread
#[allow(clippy::too_many_arguments)]
fn wifi_ssid_watcher(
    scan_interval: u64,
    server: Arc<Server>,
    bucket_id: String,
    ssids: Arc<Mutex<Vec<String>>>,
    location_opts: LocationOptions,
    location_precision: u32,
    location_bucket: Option<String>,
) {
    loop {
        // Record the start time of this iteration
        let loop_start = Instant::now();

        // Get current Wi-Fi SSIDs
        match get_wifi_ssids(&location_opts) {
            Ok(scan) => {
                let WifiScan {
                    connected: connected_ssid,
                    networks: detected_ssids,
                    location,
                } = scan;

                // Update the shared SSID list
                let mut ssids_guard = ssids.lock().unwrap();
                *ssids_guard = detected_ssids.clone();
                drop(ssids_guard); // Release the lock

                // Create event data
                let mut data_map = Map::new();

                // Add SSIDs as an array
                let ssids_json: Vec<Value> = detected_ssids
                    .iter()
                    .map(|ssid| Value::String(ssid.clone()))
                    .collect();

                data_map.insert("ssids".to_string(), Value::Array(ssids_json));

                // No need to add connected_ssid as a separate field since it's already in the title

                // Set title to connected network or "Not connected"
                let title = match connected_ssid {
                    Some(ssid) => ssid,
                    None => {
                        if detected_ssids.is_empty() {
                            "No Wi-Fi networks".to_string()
                        } else {
                            "Not connected".to_string()
                        }
                    }
                };

                data_map.insert("title".to_string(), Value::String(title));

                // Create and send event
                let event = Event {
                    id: None,
                    timestamp: Utc::now(),
                    duration: TimeDelta::seconds(scan_interval as i64),
                    data: data_map,
                };

                match server.heartbeat(&bucket_id, &event, scan_interval) {
                    Ok(_) => (),
                    Err(e) => eprintln!("Error queueing Wi-Fi heartbeat: {}", e),
                }

                if let Some(location_bucket) = &location_bucket {
                    match location {
                        Some(fix) => send_location_event(
                            &server,
                            location_bucket,
                            &fix,
                            location_precision,
                            scan_interval,
                        ),
                        None => eprintln!("No location fix available for this scan"),
                    }
                }
            }
            Err(e) => {
                eprintln!("Error scanning Wi-Fi networks: {}", e);
            }
        }

        // Calculate how much time has elapsed in this iteration
        let elapsed = loop_start.elapsed();

        // Calculate the time to sleep to maintain consistent intervals
        if elapsed < Duration::from_secs(scan_interval) {
            let sleep_time = Duration::from_secs(scan_interval) - elapsed;
            sleep(sleep_time);
        } else {
            // If operations took longer than scan_interval, don't sleep
            eprintln!(
                "Warning: Wi-Fi scan operations took longer than polling interval ({:?} > {}s)",
                elapsed, scan_interval
            );
        }
    }
}

/// Whether this build can produce a location fix at all.
fn location_supported() -> bool {
    cfg!(all(target_os = "macos", feature = "macos-wifi-helper"))
}

/// Send a position fix to the location bucket.
///
/// Only the rounded coordinates and the place name go into the event: the raw
/// accuracy and altitude change on every fix, which would stop identical
/// consecutive heartbeats from merging into one event while you sit still.
fn send_location_event(
    server: &Server,
    bucket_id: &str,
    fix: &LocationFix,
    precision: u32,
    scan_interval: u64,
) {
    let (latitude, longitude) = fix.rounded(precision);

    let title = fix.place.clone().unwrap_or_else(|| {
        format!(
            "{:.*}, {:.*}",
            precision as usize, latitude, precision as usize, longitude
        )
    });

    let mut data_map = Map::new();
    data_map.insert("title".to_string(), Value::String(title));
    data_map.insert("latitude".to_string(), Value::from(latitude));
    data_map.insert("longitude".to_string(), Value::from(longitude));
    if let Some(place) = &fix.place {
        data_map.insert("place".to_string(), Value::String(place.clone()));
    }
    if let Some(country) = &fix.country {
        data_map.insert("country".to_string(), Value::String(country.clone()));
    }

    let event = Event {
        id: None,
        timestamp: Utc::now(),
        duration: TimeDelta::seconds(scan_interval as i64),
        data: data_map,
    };

    if let Err(e) = server.heartbeat(bucket_id, &event, scan_interval) {
        eprintln!("Error queueing location heartbeat: {}", e);
    } else if let Some(accuracy) = fix.accuracy {
        println!("Location fix accurate to {:.0}m", accuracy);
    }
}

/// Get available Wi-Fi SSIDs (and, on macOS, a location fix) using platform-specific commands
fn get_wifi_ssids(location_opts: &LocationOptions) -> Result<WifiScan, String> {
    #[cfg(target_os = "macos")]
    {
        get_wifi_ssids_macos(location_opts)
    }

    #[cfg(target_os = "linux")]
    {
        let _ = location_opts;
        get_wifi_ssids_linux().map(WifiScan::from_networks)
    }
    #[cfg(target_os = "windows")]
    {
        let _ = location_opts;
        get_wifi_ssids_windows().map(WifiScan::from_networks)
    }
}

#[cfg(target_os = "macos")]
fn get_wifi_ssids_macos(location_opts: &LocationOptions) -> Result<WifiScan, String> {
    // Try the CoreWLAN/CoreLocation Swift helper first (the only reliable path on
    // macOS 14+, and the only one that can produce a location fix)
    #[cfg(feature = "macos-wifi-helper")]
    {
        if let Some(scan) = try_wifi_helper(location_opts) {
            return Ok(scan);
        }
    }

    // Legacy fallback: networksetup + airport (both redacted on macOS 14+, but kept
    // for older systems or when the helper hasn't been built). No location here —
    // there is no way to reach CoreLocation without the helper bundle.
    let _ = location_opts;

    let wifi_device = get_macos_wifi_device()?;

    let wifi_status = Command::new("networksetup")
        .args(["-getairportpower", &wifi_device])
        .output()
        .map_err(|e| format!("Failed to check Wi-Fi status: {}", e))?;
    let status_str = String::from_utf8_lossy(&wifi_status.stdout);
    let wifi_enabled = status_str.contains("On");

    let mut wifi_was_disabled = false;
    if !wifi_enabled {
        wifi_was_disabled = true;
        Command::new("networksetup")
            .args(["-setairportpower", &wifi_device, "on"])
            .output()
            .map_err(|e| format!("Failed to enable Wi-Fi: {}", e))?;
        sleep(Duration::from_secs(2));
    }

    let connected_output = Command::new("networksetup")
        .args(["-getairportnetwork", &wifi_device])
        .output()
        .map_err(|e| format!("Failed to get current Wi-Fi network: {}", e))?;
    let connected_str = String::from_utf8_lossy(&connected_output.stdout);
    let connected_ssid = parse_connected_ssid_macos(&connected_str);

    let mut ssids: Vec<String> = Vec::new();
    if let Some(ref ssid) = connected_ssid {
        ssids.push(ssid.clone());
    }

    // airport -s is deprecated since macOS 14.4 and only emits a warning; skip if that's all we get
    let airport_path =
        "/System/Library/PrivateFrameworks/Apple80211.framework/Versions/Current/Resources/airport";
    if Path::new(airport_path).exists()
        && let Ok(out) = Command::new(airport_path).args(["-s"]).output()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let is_only_warning = stdout.to_ascii_lowercase().contains("deprecated")
            && stdout.lines().filter(|l| !l.trim().is_empty()).count() <= 3;
        if out.status.success()
            && !is_only_warning
            && let Ok(list) = parse_airport_scan_macos(&stdout)
        {
            let mut set = std::collections::BTreeSet::new();
            for s in ssids.iter() {
                set.insert(s.clone());
            }
            for s in list {
                set.insert(s);
            }
            ssids = set.into_iter().collect();
        }
    }

    if wifi_was_disabled {
        Command::new("networksetup")
            .args(["-setairportpower", &wifi_device, "off"])
            .output()
            .ok();
    }

    Ok(WifiScan::from_networks((connected_ssid, ssids)))
}

/// Locate `aw-wifi-helper.app`: check the stable user install path first, then
/// fall back to a bundle alongside the main executable.
#[cfg(all(target_os = "macos", feature = "macos-wifi-helper"))]
fn find_wifi_helper_app() -> Option<std::path::PathBuf> {
    // 1. Stable install: ~/Library/Application Support/aw-watcher-network/
    if let Some(home) = std::env::var_os("HOME") {
        let stable = std::path::PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("aw-watcher-network")
            .join("aw-wifi-helper.app");
        if stable.exists() {
            return Some(stable);
        }
    }
    // 2. Same directory as the running binary
    let exe_dir = std::env::current_exe().ok()?;
    let alongside = exe_dir.parent()?.join("aw-wifi-helper.app");
    if alongside.exists() {
        return Some(alongside);
    }
    None
}

/// Call the bundled Swift CoreWLAN/CoreLocation helper via `open -W` and parse its
/// JSON output.
///
/// We launch through LaunchServices (`open -W`) rather than executing the binary
/// directly. This gives the helper a proper user-session context so macOS can
/// display the Location Services authorization dialog and persist the TCC grant.
/// The helper writes its JSON result to a temp file (passed as argv[1]); any
/// further arguments select the optional location fix.
#[cfg(all(target_os = "macos", feature = "macos-wifi-helper"))]
fn try_wifi_helper(location_opts: &LocationOptions) -> Option<WifiScan> {
    let app_bundle = find_wifi_helper_app()?;

    // Temp file for the helper to write its JSON output into
    let tmp_out = std::env::temp_dir().join(format!("aw-wifi-{}.json", std::process::id()));

    let mut helper_args: Vec<String> = Vec::new();
    if location_opts.enabled {
        helper_args.push("--location".to_string());
        helper_args.push("--accuracy".to_string());
        helper_args.push(location_opts.accuracy.clone());
        if !location_opts.reverse_geocode {
            helper_args.push("--no-reverse-geocode".to_string());
        }
    }

    let (tx, rx) = mpsc::channel();
    let bundle = app_bundle.clone();
    let tmp = tmp_out.clone();
    thread::spawn(move || {
        // `open -W -F <app> --args <output_path> [helper flags]`
        //   -W: wait for the app to quit before returning
        //   -F: always open a fresh instance (don't reuse a running one)
        let result = Command::new("open")
            .args(["-W", "-F"])
            .arg(&bundle)
            .arg("--args")
            .arg(&tmp)
            .args(&helper_args)
            .output();
        let _ = tx.send(result);
    });

    let open_result = rx.recv_timeout(Duration::from_secs(40));
    let json = std::fs::read_to_string(&tmp_out);
    let _ = std::fs::remove_file(&tmp_out);

    match open_result {
        Err(_) => {
            eprintln!("Wi-Fi helper timed out");
            return None;
        }
        Ok(Err(e)) => {
            eprintln!("Wi-Fi helper launch error: {}", e);
            return None;
        }
        Ok(Ok(_)) => {}
    }

    parse_wifi_helper_output(&json.ok()?)
}

#[cfg(all(target_os = "macos", feature = "macos-wifi-helper"))]
fn parse_wifi_helper_output(json: &str) -> Option<WifiScan> {
    let v: Value = serde_json::from_str(json.trim()).ok()?;
    let connected = v
        .get("connected")
        .and_then(|c| c.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let networks = v
        .get("networks")
        .and_then(|n| n.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Some(WifiScan {
        connected,
        networks,
        location: v.get("location").and_then(parse_location_fix),
    })
}

/// Parse the `location` object emitted by the Swift helper. Absent, null, or
/// missing coordinates all mean "no fix this round", which is not an error —
/// the helper reports the Wi-Fi scan either way.
#[cfg(all(target_os = "macos", feature = "macos-wifi-helper"))]
fn parse_location_fix(value: &Value) -> Option<LocationFix> {
    let obj = value.as_object()?;
    let string_field = |key: &str| {
        obj.get(key)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    };

    Some(LocationFix {
        latitude: obj.get("latitude")?.as_f64()?,
        longitude: obj.get("longitude")?.as_f64()?,
        accuracy: obj.get("accuracy").and_then(|v| v.as_f64()),
        place: string_field("place"),
        country: string_field("country"),
    })
}

#[cfg(target_os = "macos")]
fn get_macos_wifi_device() -> Result<String, String> {
    let output = Command::new("networksetup")
        .args(["-listallhardwareports"])
        .output()
        .map_err(|e| format!("Failed to list hardware ports: {}", e))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let lines = text.lines();
    let mut last_was_wifi = false;
    for line in lines {
        if line.trim().starts_with("Hardware Port: Wi-Fi") {
            last_was_wifi = true;
            continue;
        }
        if last_was_wifi && line.trim().starts_with("Device:") {
            let parts: Vec<&str> = line.splitn(2, ':').collect();
            if parts.len() == 2 {
                let dev = parts[1].trim().to_string();
                if !dev.is_empty() {
                    return Ok(dev);
                }
            }
        }
        if line.trim().is_empty() {
            last_was_wifi = false;
        }
    }
    // Fallback to en0 if not found
    Ok("en0".to_string())
}

#[cfg(target_os = "macos")]
fn parse_connected_ssid_macos(output: &str) -> Option<String> {
    // Expected: "Current Wi-Fi Network: <SSID>"
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("Current Wi-Fi Network:") {
            let ssid = rest.trim();
            if !ssid.is_empty() && !ssid.to_lowercase().contains("redacted") {
                return Some(ssid.to_string());
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn parse_airport_scan_macos(output: &str) -> Result<Vec<String>, String> {
    // airport -s prints a table; SSID is the first column (can contain spaces)
    // We parse by taking characters up to the RSSI column start when possible, otherwise split on two+ spaces
    let split_re = Regex::new(r"\s{2,}").map_err(|e| format!("Regex error: {}", e))?;
    let mut ssids = HashSet::new();
    for (idx, line) in output.lines().enumerate() {
        // Skip header line(s)
        if idx == 0 && line.to_ascii_lowercase().contains("ssid") && line.contains("bssid") {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Heuristic: SSID is before two or more spaces followed by a hex bssid
        // Split by two or more spaces
        let parts: Vec<&str> = split_re.split(trimmed).collect();
        if !parts.is_empty() {
            let ssid = parts[0].trim();
            if !ssid.is_empty() && !ssid.to_lowercase().contains("redacted") {
                ssids.insert(ssid.to_string());
            }
        }
    }
    let mut v: Vec<String> = ssids.into_iter().collect();
    v.sort();
    Ok(v)
}

#[cfg(target_os = "linux")]
fn get_wifi_ssids_linux() -> Result<(Option<String>, Vec<String>), String> {
    // Check if Wi-Fi is enabled (using nmcli)
    let wifi_status = Command::new("nmcli")
        .args(&["radio", "wifi"])
        .output()
        .map_err(|e| format!("Failed to check Wi-Fi status: {}", e))?;

    let status_str = String::from_utf8_lossy(&wifi_status.stdout);
    let wifi_enabled = status_str.trim() == "enabled";

    let mut wifi_was_disabled = false;

    // Turn on Wi-Fi if it's off
    if !wifi_enabled {
        wifi_was_disabled = true;
        Command::new("nmcli")
            .args(&["radio", "wifi", "on"])
            .output()
            .map_err(|e| format!("Failed to enable Wi-Fi: {}", e))?;

        // Wait a moment for Wi-Fi to initialize
        sleep(Duration::from_secs(2));
    }

    // Get currently connected network
    let connected_network = if wifi_enabled || wifi_was_disabled {
        let conn_output = Command::new("nmcli")
            .args(&["-t", "connection", "show", "--active"])
            .output()
            .ok();

        if let Some(output) = conn_output {
            let conn_str = String::from_utf8_lossy(&output.stdout);
            for line in conn_str.lines() {
                let parts: Vec<&str> = line.split(':').collect();
                if parts.len() >= 3 && parts[2] == "wifi" {
                    // Found connected Wi-Fi network
                    return Ok((Some(parts[0].to_string()), vec![parts[0].to_string()]));
                }
            }
        }
        None
    } else {
        None
    };

    // Try to scan with nmcli first (most common)
    let scan_output = Command::new("nmcli")
        .args(&["-t", "device", "wifi", "list"])
        .output()
        .or_else(|_| {
            // Try with iwlist if nmcli fails
            Command::new("iwlist")
                .args(&["scanning"])
                .output()
                .map_err(|e| format!("Failed to scan Wi-Fi networks: {}", e))
        })?;

    // Restore previous Wi-Fi state if it was disabled
    if wifi_was_disabled {
        Command::new("nmcli")
            .args(&["radio", "wifi", "off"])
            .output()
            .ok(); // Ignore errors here
    }

    // Parse the output
    let output_str = String::from_utf8_lossy(&scan_output.stdout);
    let (_, ssids) = parse_wifi_output_linux(&output_str)?;

    Ok((connected_network, ssids))
}

#[cfg(target_os = "linux")]
fn parse_wifi_output_linux(output: &str) -> Result<(Option<String>, Vec<String>), String> {
    let mut ssids = HashSet::new();
    let mut connected_ssid: Option<String> = None;

    // Check which tool's output we're dealing with
    if output.contains("SSID:") || output.contains(":SSID:") {
        // Parse nmcli output with regex
        let nmcli_regex = Regex::new(r"(?m).*?:.*?:(.*?):")
            .map_err(|e| format!("Invalid regex for nmcli: {}", e))?;

        // Look for the connected network (marked with *)
        let connected_regex = Regex::new(r"(?m).*?\*:.*?:(.*?):")
            .map_err(|e| format!("Invalid regex for nmcli connected: {}", e))?;

        // First try to find the connected network
        for cap in connected_regex.captures_iter(output) {
            if let Some(m) = cap.get(1) {
                let ssid = m.as_str().trim();
                if !ssid.is_empty() {
                    connected_ssid = Some(ssid.to_string());
                    break;
                }
            }
        }

        // Then collect all networks
        for cap in nmcli_regex.captures_iter(output) {
            if let Some(m) = cap.get(1) {
                let ssid = m.as_str().trim();
                if !ssid.is_empty() {
                    ssids.insert(ssid.to_string());
                }
            }
        }
    } else if output.contains("ESSID:") {
        // Parse iwlist output with regex
        let iwlist_regex = Regex::new(r#"ESSID:"([^"]*)"#)
            .map_err(|e| format!("Invalid regex for iwlist: {}", e))?;

        // Parse for currently connected network
        // Note: iwlist doesn't directly show connected state in scan results
        // This will be handled by the nmcli connection check earlier

        for cap in iwlist_regex.captures_iter(output) {
            if let Some(m) = cap.get(1) {
                let ssid = m.as_str().trim();
                if !ssid.is_empty() {
                    ssids.insert(ssid.to_string());
                }
            }
        }
    }

    // Convert to sorted Vec
    let mut ssids_vec: Vec<String> = ssids.into_iter().collect();
    ssids_vec.sort();

    Ok((connected_ssid, ssids_vec))
}

// Windows
#[cfg(target_os = "windows")]
fn get_wifi_ssids_windows() -> Result<(Option<String>, Vec<String>), String> {
    let connected_output = Command::new("powershell")
        .args(&["-Command", "netsh wlan show interfaces"])
        .output()
        .map_err(|e| format!("Failed to run netsh for connected SSID: {}", e))?;

    let connected_str = String::from_utf8_lossy(&connected_output.stdout);
    let connected_ssid = parse_connected_ssid_windows(&connected_str);

    let scan_output = Command::new("powershell")
        .args(&["-Command", "netsh wlan show networks"])
        .output()
        .map_err(|e| format!("Failed to run netsh for networks: {}", e))?;

    let scan_str = String::from_utf8_lossy(&scan_output.stdout);
    let ssids = parse_wifi_output_windows(&scan_str)?;

    Ok((connected_ssid, ssids))
}

#[cfg(target_os = "windows")]
fn parse_connected_ssid_windows(output: &str) -> Option<String> {
    for line in output.lines() {
        if line.trim_start().starts_with("SSID") && !line.contains("BSSID") {
            let parts: Vec<&str> = line.splitn(2, ':').collect();
            if parts.len() == 2 {
                let ssid = parts[1].trim();
                if !ssid.is_empty() && ssid != "N/A" {
                    return Some(ssid.to_string());
                }
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn parse_wifi_output_windows(output: &str) -> Result<Vec<String>, String> {
    let mut ssids = HashSet::new();
    let ssid_regex =
        Regex::new(r"^\s*SSID\s+\d+\s*:\s*(.+)$").map_err(|e| format!("Regex error: {}", e))?;

    for line in output.lines() {
        if let Some(caps) = ssid_regex.captures(line) {
            let ssid = caps[1].trim();
            if !ssid.is_empty() {
                ssids.insert(ssid.to_string());
            }
        }
    }

    let mut ssids_vec: Vec<String> = ssids.into_iter().collect();
    ssids_vec.sort();
    Ok(ssids_vec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fix(latitude: f64, longitude: f64) -> LocationFix {
        LocationFix {
            latitude,
            longitude,
            accuracy: None,
            place: None,
            country: None,
        }
    }

    #[test]
    fn rounds_coordinates_to_requested_precision() {
        let f = fix(-0.365_291_7, 35.933_688_2);
        assert_eq!(f.rounded(4), (-0.3653, 35.9337));
        assert_eq!(f.rounded(2), (-0.37, 35.93));
        assert_eq!(f.rounded(0), (-0.0, 36.0));
    }

    #[test]
    fn nearby_fixes_collapse_to_the_same_rounded_point() {
        // ~2m apart: identical event data, so the heartbeats merge into one event.
        assert_eq!(
            fix(-0.365_291, 35.933_688).rounded(3),
            fix(-0.365_311, 35.933_699).rounded(3)
        );
    }

    #[cfg(all(target_os = "macos", feature = "macos-wifi-helper"))]
    #[test]
    fn parses_helper_output_with_location() {
        let json = r#"{
            "connected": "HomeNet",
            "networks": ["HomeNet", "Neighbour"],
            "location": {
                "latitude": -0.3652917,
                "longitude": 35.9336882,
                "accuracy": 35,
                "accuracy_authorization": "full",
                "place": "Egerton, Nakuru, Kenya",
                "country": "Kenya"
            }
        }"#;

        let scan = parse_wifi_helper_output(json).expect("should parse");
        assert_eq!(scan.connected.as_deref(), Some("HomeNet"));
        assert_eq!(scan.networks.len(), 2);

        let location = scan.location.expect("location should be present");
        assert_eq!(location.accuracy, Some(35.0));
        assert_eq!(location.place.as_deref(), Some("Egerton, Nakuru, Kenya"));
        assert_eq!(location.rounded(4), (-0.3653, 35.9337));
    }

    #[cfg(all(target_os = "macos", feature = "macos-wifi-helper"))]
    #[test]
    fn parses_helper_output_without_location() {
        // Both the pre-location output shape and an explicit null must be accepted.
        for json in [
            r#"{"connected": "HomeNet", "networks": ["HomeNet"]}"#,
            r#"{"connected": "HomeNet", "networks": ["HomeNet"], "location": null}"#,
            r#"{"connected": null, "networks": [], "location": {"accuracy": 35}}"#,
        ] {
            let scan = parse_wifi_helper_output(json).expect("should parse");
            assert!(scan.location.is_none(), "unexpected fix from: {json}");
        }
    }
}
