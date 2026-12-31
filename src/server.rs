//! Connecting to the ActivityWatch server: which one, with which key, and the offline
//! queue every heartbeat goes through.

use aw_client_rust::blocking::AwClient;
use aw_client_rust::config::{self, ClientConfig};
use aw_client_rust::queue::{RequestQueue, default_queue_path};
use aw_models::Event;
use clap::Parser;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CLIENT_NAME: &str = "aw-watcher-network";
const DEFAULT_PROFILE: &str = "default";
const TESTING_PROFILE: &str = "testing";

/// Network connectivity and Wi-Fi watcher for ActivityWatch
#[derive(Debug, Default, Parser)]
#[command(version)]
pub struct Cli {
    /// Server hostname [default: from aw-client.toml, else 127.0.0.1]
    #[arg(long)]
    host: Option<String>,

    /// Server port [default: from aw-client.toml, else 5600, or 5666 with --testing]
    #[arg(long)]
    port: Option<u16>,

    /// Use the testing server (`[server-testing]` in aw-client.toml).
    /// Same as AW_PROFILE=testing
    #[arg(long)]
    testing: bool,

    /// How to reach the server; https is for one behind a TLS proxy
    #[arg(long, default_value = "http", value_parser = ["http", "https"])]
    protocol: String,

    /// API key [default: from the config of this profile's local aw-server-rust]
    #[arg(long, env = "AW_API_KEY", hide_env_values = true)]
    api_key: Option<String>,
}

/// The connection shared by every watcher thread. There is one per process, because the
/// client holds a single-instance lock for as long as it lives.
pub struct Server {
    client: AwClient,
    queue: RequestQueue,
    commit_interval: f64,
}

impl Server {
    /// Set up the client and its queue. The server doesn't have to be running: heartbeats
    /// are kept on disk until it is.
    pub fn connect(cli: Cli) -> Result<Server, Box<dyn Error>> {
        let profile = resolve_profile(cli.testing, std::env::var("AW_PROFILE").ok())?;
        let testing = profile == TESTING_PROFILE;
        let configured = config::load_config_with_warning(testing, |warning| {
            eprintln!("Warning: {warning}");
        });
        let target = resolve_target(&cli, &configured);
        let api_key = cli
            .api_key
            .filter(|key| !key.is_empty())
            .or_else(|| local_api_key(&target.hostname, &profile));

        let client = AwClient::new_with_protocol(
            &cli.protocol,
            &target.hostname,
            target.port,
            CLIENT_NAME,
            api_key,
        )?;
        let queue_path = default_queue_path(&queue_name(&target, &configured), testing)
            .ok_or("no data directory for the request queue")?;
        let queue = client.request_queue_at(queue_path)?;
        queue.set_commit_interval(target.commit_interval);

        Ok(Server {
            client,
            queue,
            commit_interval: target.commit_interval,
        })
    }

    pub fn url(&self) -> &str {
        self.client.baseurl.as_str()
    }

    /// Have the bucket created whenever the queue connects.
    pub fn register_bucket(&self, bucket_id: &str, event_type: &str) {
        self.queue.register_bucket(bucket_id, event_type);
    }

    /// Queue a heartbeat that is repeated every `interval` seconds.
    pub fn heartbeat(&self, bucket_id: &str, event: &Event, interval: u64) -> std::io::Result<()> {
        let interval = interval as f64;
        self.queue.heartbeat(bucket_id, event, interval)?;
        // The queue holds the latest heartbeat back to merge it with the next one. When
        // the next one is further away than the commit interval, that only delays it.
        if interval >= self.commit_interval {
            self.queue.flush()?;
        }
        Ok(())
    }

    /// Save heartbeats still being merged, and give a connected server a moment to receive
    /// them. Whatever isn't delivered is sent on the next start.
    pub fn shutdown(&self) {
        if let Err(e) = self.queue.flush() {
            eprintln!("Error saving pending heartbeats: {e}");
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while self.queue.is_connected() && !self.queue.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Command-line flags win over aw-client.toml.
fn resolve_target(cli: &Cli, configured: &ClientConfig) -> ClientConfig {
    ClientConfig {
        hostname: cli
            .host
            .clone()
            .unwrap_or_else(|| configured.hostname.clone()),
        port: cli.port.unwrap_or(configured.port),
        commit_interval: configured.commit_interval,
    }
}

/// Name of the queue file. A server picked with flags gets its own, so heartbeats queued
/// for one server are never delivered to another.
fn queue_name(target: &ClientConfig, configured: &ClientConfig) -> String {
    if target == configured {
        return CLIENT_NAME.to_string();
    }
    let host: String = target
        .hostname
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' => c,
            _ => '_',
        })
        .collect();
    format!("{CLIENT_NAME}-at-{host}-on-{}", target.port)
}

/// The ActivityWatch profile to run in. aw-tauri exports it as `AW_PROFILE` to the watchers
/// it starts; `--testing` wins over it, as in aw-tauri.
fn resolve_profile(testing: bool, env: Option<String>) -> Result<String, String> {
    if testing {
        return Ok(TESTING_PROFILE.to_string());
    }
    let Some(profile) = env.filter(|profile| !profile.is_empty()) else {
        return Ok(DEFAULT_PROFILE.to_string());
    };
    // The name becomes part of a path. Same rule as the server and aw-tauri.
    let valid = profile.len() <= 32
        && profile.starts_with(|c: char| c.is_ascii_lowercase())
        && profile
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if valid {
        Ok(profile)
    } else {
        Err(format!("invalid AW_PROFILE {profile:?}"))
    }
}

/// API key of this profile's aw-server-rust on this computer. Never used for a remote host.
///
/// The port in the server config is deliberately not compared: aw-tauri overrides it with
/// its own setting, so the file can name a different port than the server listens on.
fn local_api_key(host: &str, profile: &str) -> Option<String> {
    if !matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") {
        return None;
    }
    let config_root = if cfg!(windows) {
        dirs::data_local_dir()
    } else {
        dirs::config_dir()
    }?;
    let testing_is_isolated = [
        Some(config_root.clone()),
        dirs::data_dir(),
        dirs::cache_dir(),
    ]
    .into_iter()
    .flatten()
    .any(|root| root.join("activitywatch-testing").is_dir());
    read_api_key(&server_config_path(
        &config_root,
        profile,
        testing_is_isolated,
    ))
}

/// Where aw-server-rust keeps a profile's config. Profiles have their own directory, except
/// that testing stays in the default one on installs that predate profiles.
fn server_config_path(config_root: &Path, profile: &str, testing_is_isolated: bool) -> PathBuf {
    let (app_dir, file) = match profile {
        DEFAULT_PROFILE => ("activitywatch".to_string(), "config.toml"),
        TESTING_PROFILE if !testing_is_isolated => {
            ("activitywatch".to_string(), "config-testing.toml")
        }
        _ => (format!("activitywatch-{profile}"), "config.toml"),
    };
    config_root.join(app_dir).join("aw-server-rust").join(file)
}

fn read_api_key(path: &Path) -> Option<String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!("Warning: could not read {}: {e}", path.display());
            }
            return None;
        }
    };
    match parse_api_key(&raw) {
        Ok(key) => key,
        Err(e) => {
            // The toml error's Display quotes the offending line, which could be the key.
            eprintln!(
                "Warning: ignoring invalid {}: {}",
                path.display(),
                e.message()
            );
            None
        }
    }
}

fn parse_api_key(raw: &str) -> Result<Option<String>, toml::de::Error> {
    let table: toml::Table = raw.parse()?;
    Ok(table
        .get("auth")
        .and_then(|auth| auth.get("api_key"))
        .and_then(|key| key.as_str())
        .filter(|key| !key.is_empty())
        .map(str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_override_the_configured_server_and_get_their_own_queue() {
        let configured = ClientConfig::default_for(false);

        let target = resolve_target(&Cli::default(), &configured);
        assert_eq!(target, configured);
        assert_eq!(queue_name(&target, &configured), "aw-watcher-network");

        let cli = Cli::parse_from(["aw-watcher-network-rs", "--host", "[::1]", "--port", "5700"]);
        let target = resolve_target(&cli, &configured);
        assert_eq!((target.hostname.as_str(), target.port), ("[::1]", 5700));
        assert_eq!(
            queue_name(&target, &configured),
            "aw-watcher-network-at-___1_-on-5700"
        );
    }

    #[test]
    fn profile_comes_from_the_flag_then_the_environment() {
        let profile = |testing, env: Option<&str>| resolve_profile(testing, env.map(String::from));

        assert_eq!(profile(false, None).unwrap(), "default");
        assert_eq!(profile(false, Some("")).unwrap(), "default");
        assert_eq!(profile(false, Some("research")).unwrap(), "research");
        assert_eq!(profile(true, Some("research")).unwrap(), "testing");
        assert!(profile(false, Some("../elsewhere")).is_err());
    }

    #[test]
    fn each_profile_reads_its_own_server_config() {
        let path = |profile, isolated| server_config_path(Path::new("cfg"), profile, isolated);

        for isolated in [false, true] {
            assert_eq!(
                path("default", isolated),
                Path::new("cfg/activitywatch/aw-server-rust/config.toml")
            );
            assert_eq!(
                path("research", isolated),
                Path::new("cfg/activitywatch-research/aw-server-rust/config.toml")
            );
        }
        assert_eq!(
            path("testing", true),
            Path::new("cfg/activitywatch-testing/aw-server-rust/config.toml")
        );
        assert_eq!(
            path("testing", false),
            Path::new("cfg/activitywatch/aw-server-rust/config-testing.toml")
        );
    }

    #[test]
    fn reads_the_api_key_unless_it_is_unset() {
        assert_eq!(
            parse_api_key("port = 5600\n[auth]\napi_key = \"test-key\"\n").unwrap(),
            Some("test-key".to_string())
        );
        for unset in ["", "[auth]\n", "[auth]\napi_key = \"\"\n"] {
            assert_eq!(parse_api_key(unset).unwrap(), None);
        }
        assert_eq!(local_api_key("example.com", "default"), None);
    }
}
