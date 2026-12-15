//! Arma presence and routing for a single voice call.
use std::{collections::{BTreeMap, BTreeSet}, io::Write, path::Path, time::Duration};

use reqwest::{redirect::Policy, Client, Url};
use serde::{Deserialize, Serialize};
use tokio::{sync::watch, time};

const POLL: Duration = Duration::from_millis(400);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Hidden,
    Waiting,
    Starting,
    Paused,
    Ready {
        direct_m: u16,
        radio_m: u16,
    },
    Active {
        direct_m: u16,
        radio_m: u16,
        proximity_players: BTreeSet<String>,
        out_of_range: BTreeSet<String>,
    },
    Lost,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub(super) struct Peer {
    pub gain: u8,
    #[serde(default)]
    pub radio_filter: Option<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Route {
    #[default]
    Normal,
    Blocked,
    Active {
        peers: BTreeMap<String, Peer>,
        tx_peers: BTreeMap<String, Peer>,
        radio_effect: bool,
    },
}

impl Route {
    pub fn is_proximity(&self) -> bool {
        !matches!(self, Self::Normal)
    }

    pub fn blocks_microphone(&self) -> bool {
        match self {
            Self::Normal => false,
            Self::Blocked => true,
            Self::Active { .. } => false,
        }
    }

    pub fn allows_transmit(&self, identity: &str) -> bool {
        match self {
            Self::Normal => true,
            Self::Blocked => false,
            Self::Active { tx_peers, .. } => tx_peers.get(identity).is_some_and(|peer| peer.gain > 0),
        }
    }

    pub fn sound(&self, identity: &str) -> (u8, u8) {
        match self {
            Self::Normal => (100, 0),
            Self::Blocked => (0, 0),
            Self::Active {
                peers,
                radio_effect,
                ..
            } => peers
                .get(identity)
                .map_or((0, 0), |peer| {
                    (peer.gain, if *radio_effect { peer.radio_filter.unwrap_or(0) } else { 0 })
                }),
        }
    }
}

#[derive(Deserialize, Serialize)]
pub struct Config {
    url: String,
    token: String,
    #[serde(default = "default_radio_effect")]
    radio_effect: bool,
}

fn default_radio_effect() -> bool {
    true
}

impl Config {
    /// The bridge has its own pairing token, separate from Stonks credentials.
    pub fn load(preferences: &Path) -> Option<Self> {
        let data = std::fs::read(Self::path(preferences)).ok()?;
        let config: Self = serde_json::from_slice(&data).ok()?;
        config.valid().then_some(config)
    }

    pub fn new(url: &str, token: &str, radio_effect: bool) -> Option<Self> {
        let config = Self {
            url: url.trim().to_owned(),
            token: token.trim().to_owned(),
            radio_effect,
        };
        config.valid().then_some(config)
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn radio_effect(&self) -> bool {
        self.radio_effect
    }

    pub fn save(&self, preferences: &Path) -> std::io::Result<()> {
        let path = Self::path(preferences);
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(file.as_file_mut(), self)?;
        file.flush()?;
        file.persist(path)?;
        Ok(())
    }

    pub fn remove(preferences: &Path) -> std::io::Result<()> {
        match std::fs::remove_file(Self::path(preferences)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    fn valid(&self) -> bool {
        self.endpoint().is_some()
            && self.token.len() == 64
            && self
                .token
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }

    pub fn path(preferences: &Path) -> std::path::PathBuf {
        preferences.with_file_name("arma-proximity.json")
    }

    fn endpoint(&self) -> Option<Url> {
        let mut url = Url::parse(&self.url).ok()?;
        let loopback = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
        if (url.scheme() != "https" && !(url.scheme() == "http" && loopback))
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        url.path_segments_mut()
            .ok()?
            .pop_if_empty()
            .extend(["v1", "voice"]);
        Some(url)
    }
}

/// Exchange a short-lived server-issued pairing code for this Stonks account's
/// long-lived bridge token. The code itself is consumed by the bridge.
pub async fn claim_token(bridge_url: &str, code: &str, identity: &str) -> Result<String, String> {
    use reqwest::redirect::Policy;

    let normalized_code = if code.len() == 43
        && code.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        code.to_owned()
    } else {
        let short: String = code
            .chars()
            .filter(|ch| !ch.is_ascii_whitespace() && *ch != '-')
            .map(|ch| ch.to_ascii_uppercase())
            .collect();
        if short.len() != 16 || !short.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("Invalid Arma pairing code".into());
        }
        short
    };
    if identity.is_empty() || identity.len() > 100
        || !identity.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    { return Err("Invalid Arma pairing link".into()); }
    let mut endpoint = Url::parse(bridge_url).map_err(|_| "Invalid bridge URL")?;
    let local = matches!(endpoint.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
    if (endpoint.scheme() != "https" && !(endpoint.scheme() == "http" && local))
        || !endpoint.username().is_empty() || endpoint.password().is_some()
        || endpoint.query().is_some() || endpoint.fragment().is_some()
    { return Err("Invalid bridge URL".into()); }
    endpoint.path_segments_mut().map_err(|_| "Invalid bridge URL")?
        .pop_if_empty().extend(["v1", "claim"]);
    let client = Client::builder().timeout(Duration::from_secs(4)).redirect(Policy::none())
        .build().map_err(|_| "Could not create pairing request")?;
    let response = client.post(endpoint).json(&serde_json::json!({"identity": identity, "code": normalized_code}))
        .send().await.map_err(|_| "Could not reach the Arma bridge")?;
    if !response.status().is_success() { return Err("Pairing link expired or was already used".into()); }
    let body: serde_json::Value = response.json().await.map_err(|_| "Invalid bridge response")?;
    let token = body.get("token").and_then(serde_json::Value::as_str)
        .filter(|token| token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
        .ok_or("Invalid bridge token")?;
    Ok(token.to_owned())
}

#[derive(Deserialize)]
struct Frame {
    mission: Option<String>,
    ready: bool,
    direct_m: u16,
    radio_m: u16,
    peers: BTreeMap<String, Peer>,
    #[serde(default)]
    tx_peers: Option<BTreeMap<String, Peer>>,
    #[serde(default)]
    out_of_range: Vec<String>,
}

pub struct Controls {
    pub intent: watch::Sender<bool>,
    pub status: watch::Receiver<Status>,
}

pub struct Integration {
    config: Config,
    intent: watch::Receiver<bool>,
    status: watch::Sender<Status>,
}

pub fn integration(config: Config) -> (Controls, Integration) {
    let (intent, desired) = watch::channel(false);
    let (status, view) = watch::channel(Status::Hidden);
    (
        Controls {
            intent,
            status: view,
        },
        Integration {
            config,
            intent: desired,
            status,
        },
    )
}

impl Integration {
    pub(super) async fn run(
        mut self,
        identity: String,
        channel: String,
        route: watch::Sender<Route>,
    ) {
        let Some(endpoint) = self.config.endpoint() else {
            return;
        };
        let Ok(client) = Client::builder()
            .timeout(Duration::from_millis(700))
            .redirect(Policy::none())
            .build()
        else {
            return;
        };
        let mut tick = time::interval(POLL);
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut armed = None;
        let mut ready_mission = None;
        let mut game_just_exited = false;
        let mut last_probe = None;
        let mut running = false;
        loop {
            tokio::select! {
                biased;
                change = self.intent.changed() => {
                    if change.is_err() { return }
                    if *self.intent.borrow_and_update() {
                        armed = ready_mission.clone();
                        if armed.is_some() {
                            route.send_replace(Route::Blocked);
                            self.status.send_replace(Status::Starting);
                        }
                    } else {
                        armed = None;
                        route.send_replace(Route::Normal);
                    }
                }
                _ = tick.tick() => {}
            }
            if last_probe.is_none_or(|last: time::Instant| last.elapsed() >= Duration::from_secs(2))
            {
                last_probe = Some(time::Instant::now());
                if let Ok(detected) = tokio::task::spawn_blocking(game_running).await {
                    if running && !detected {
                        game_just_exited = true;
                        armed = None;
                        ready_mission = None;
                        route.send_replace(Route::Normal);
                    } else if detected {
                        game_just_exited = false;
                    }
                    running = detected;
                }
            }
            let request = client
                .post(endpoint.clone())
                .bearer_auth(&self.config.token)
                .json(&serde_json::json!({
                    "identity": identity,
                    "channel": channel,
                    "armed_mission": armed
                }));
            let frame = async {
                let mut response = request.send().await.ok()?.error_for_status().ok()?;
                let mut body = Vec::new();
                while let Some(chunk) = response.chunk().await.ok()? {
                    if body.len() + chunk.len() > 128 * 1024 {
                        return None;
                    }
                    body.extend_from_slice(&chunk);
                }
                let frame: Frame = serde_json::from_slice(&body).ok()?;
                (frame.direct_m > 0
                    && frame.radio_m > frame.direct_m
                    && frame.peers.values().all(|peer| {
                        peer.gain <= 100 && peer.radio_filter.is_none_or(|filter| filter <= 100)
                    }))
                .then_some(frame)
            };
            let frame = tokio::select! {
                biased;
                change = self.intent.changed() => {
                    if change.is_err() { return }
                    self.intent.mark_changed();
                    continue;
                }
                result = frame => result,
            };

            ready_mission = frame
                .as_ref()
                .filter(|frame| frame.ready)
                .and_then(|frame| frame.mission.clone())
                .filter(|_| !game_just_exited);
            let (status, next) = match frame {
                Some(frame) if !game_just_exited => {
                    if frame.mission != armed {
                        armed = None;
                    }
                    if armed.is_some() && !frame.ready {
                        (Status::Paused, Route::Blocked)
                    } else if armed.is_some() {
                        let tx_peers = frame
                            .tx_peers
                            .clone()
                            .unwrap_or_else(|| frame.peers.clone());
                        (
                            Status::Active {
                                direct_m: frame.direct_m,
                                radio_m: frame.radio_m,
                                proximity_players: frame
                                    .peers
                                    .keys()
                                    .chain(frame.tx_peers.iter().flat_map(|peers| peers.keys()))
                                    .chain(frame.out_of_range.iter())
                                    .cloned()
                                    .chain(std::iter::once(identity.clone()))
                                    .collect(),
                                out_of_range: frame.out_of_range.iter().cloned().collect(),
                            },
                            Route::Active {
                                peers: frame.peers,
                                tx_peers,
                                radio_effect: self.config.radio_effect,
                            },
                        )
                    } else if ready_mission.is_some() {
                        (
                            Status::Ready {
                                direct_m: frame.direct_m,
                                radio_m: frame.radio_m,
                            },
                            Route::Normal,
                        )
                    } else if running || frame.mission.is_some() {
                        (Status::Waiting, Route::Normal)
                    } else {
                        (Status::Hidden, Route::Normal)
                    }
                }
                None if armed.is_some() => (Status::Lost, Route::Blocked),
                _ if running => (Status::Waiting, Route::Normal),
                _ => (Status::Hidden, Route::Normal),
            };
            route.send_if_modified(|current| {
                if *current == next {
                    return false;
                }
                *current = next;
                true
            });
            self.status.send_if_modified(|current| {
                if *current == status {
                    return false;
                }
                *current = status;
                true
            });
        }
    }
}

#[cfg(target_os = "linux")]
fn game_running() -> bool {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return false;
    };
    processes.flatten().any(|process| {
        if !process
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            return false;
        }
        std::fs::read(process.path().join("cmdline")).is_ok_and(|command| {
            command
                .split(|byte| *byte == 0)
                .take(2)
                .any(is_game_executable)
        })
    })
}

#[cfg(target_os = "windows")]
fn game_running() -> bool {
    use std::os::windows::process::CommandExt;

    let Some(system) = std::env::var_os("SystemRoot") else {
        return false;
    };
    let tasklist = std::path::PathBuf::from(system)
        .join("System32")
        .join("tasklist.exe");
    std::process::Command::new(tasklist)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .args(["/fo", "csv", "/nh", "/fi", "IMAGENAME eq arma3_x64.exe"])
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && output
                    .stdout
                    .split(|byte| *byte == b'"')
                    .any(is_game_executable)
        })
}

fn is_game_executable(value: &[u8]) -> bool {
    value
        .rsplit(|byte| matches!(byte, b'/' | b'\\'))
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case(b"arma3_x64.exe"))
}

/// A quiet tonal change on radio audio. Crossfade the effect and distance gain
/// to avoid clicks as players move around the range boundary.
#[derive(Default)]
pub(super) struct Mix {
    wet: f32,
    gain: Option<f32>,
    noise_state: u32,
}

impl Mix {
    pub fn sample(&mut self, sample: i16, proximity: Option<(u8, u8)>) -> i16 {
        let input = f32::from(sample);
        let (target_gain, radio_filter) = proximity.unwrap_or((100, 0));
        let filter = f32::from(radio_filter.min(100)) / 100.0;
        self.wet += 0.003 * (filter - self.wet);
        if self.noise_state == 0 {
            self.noise_state = 0xA341_316C;
        }
        self.noise_state ^= self.noise_state << 13;
        self.noise_state ^= self.noise_state >> 17;
        self.noise_state ^= self.noise_state << 5;
        let noise = f32::from(self.noise_state as u16 as i16);
        let target = f32::from(target_gain) / 100.0;
        let gain = self.gain.get_or_insert(target);
        *gain += 0.003 * (target - *gain);
        ((input * (1.0 - self.wet) + noise * self.wet) * *gain) as i16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_config_uses_scoped_https_and_can_be_removed() {
        let directory = tempfile::tempdir().unwrap();
        let preferences = directory.path().join("preferences.json");
        let token = "a".repeat(64);
        let config = Config::new("https://example.com/arma/", &token, false).unwrap();
        assert_eq!(
            config.endpoint().unwrap().as_str(),
            "https://example.com/arma/v1/voice"
        );
        assert!(Config::new("http://example.com", &token, true).is_none());
        assert!(Config::new("https://name@example.com", &token, true).is_none());
        assert!(Config::new("https://example.com?token=x", &token, true).is_none());
        config.save(&preferences).unwrap();
        let loaded = Config::load(&preferences).unwrap();
        assert_eq!(loaded.token(), token);
        assert!(!loaded.radio_effect());
        Config::remove(&preferences).unwrap();
        assert!(Config::load(&preferences).is_none());
    }

    #[test]
    fn proximity_never_grants_unlisted_peers_or_filters_direct_speech() {
        let route = Route::Active {
            peers: BTreeMap::from([
                (
                    "near".into(),
                    Peer {
                        gain: 35,
                        radio_filter: Some(0),
                    },
                ),
                (
                    "radio".into(),
                    Peer {
                        gain: 80,
                        radio_filter: Some(20),
                    },
                ),
            ]),
            tx_peers: BTreeMap::new(),
            radio_effect: true,
        };
        assert_eq!(route.sound("near"), (35, 0));
        assert_eq!(route.sound("radio"), (80, 20));
        assert_eq!(route.sound("outside"), (0, 0));
        assert!(!route.allows_transmit("outside"));
        assert!(!Route::Blocked.allows_transmit("near"));
        assert!(Route::Normal.allows_transmit("near"));
    }

    #[test]
    fn game_detection_matches_the_game_binary_only() {
        assert!(is_game_executable(
            br"Z:\SteamLibrary\common\Arma 3\Arma3_x64.exe"
        ));
        assert!(is_game_executable(b"/steam/common/Arma 3/arma3_x64.exe"));
        assert!(!is_game_executable(b"arma3launcher.exe"));
        assert!(!is_game_executable(b"arma3server_x64.exe"));
        assert!(!is_game_executable(b"backup-arma3_x64.exe"));
    }
}
