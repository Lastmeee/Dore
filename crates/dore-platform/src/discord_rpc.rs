//! Native Discord Rich Presence IPC client (Listening activity with track, artist, artwork,
//! and progress timestamps) over Windows named pipes (`\\.\pipe\discord-ipc-0..9`) or Unix sockets.

use std::io::{self, Read, Write};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Default Discord Application ID for Dore Rich Presence (can be overridden in Settings).
pub const DEFAULT_DISCORD_CLIENT_ID: &str = "1577417163550101605";

const IPC_OP_HANDSHAKE: u32 = 0;
const IPC_OP_FRAME: u32 = 1;
const RECONNECT_BACKOFF: Duration = Duration::from_secs(10);

/// Track playback snapshot displayed in Discord's "Listening to Dore" profile activity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordActivity {
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub artwork_url: Option<String>,
    pub start_unix_secs: Option<i64>,
    pub end_unix_secs: Option<i64>,
}

enum RpcCommand {
    Configure { enabled: bool, client_id: String },
    SetActivity(DiscordActivity),
    Clear,
    Shutdown,
}

/// Non-blocking handle to the background Discord Rich Presence IPC worker thread.
#[derive(Clone)]
pub struct DiscordRpcHandle {
    tx: mpsc::Sender<RpcCommand>,
}

impl DiscordRpcHandle {
    /// Spawns the background Discord RPC worker thread.
    #[must_use]
    pub fn spawn(enabled: bool, client_id: String) -> Self {
        let (tx, rx) = mpsc::channel();
        let _ = thread::Builder::new()
            .name("dore-discord-rpc".to_owned())
            .spawn(move || run_worker(rx, enabled, normalize_client_id(&client_id)));
        Self { tx }
    }

    /// Updates enabled state or Application ID (clears activity when disabled).
    pub fn configure(&self, enabled: bool, client_id: String) {
        let _ = self.tx.send(RpcCommand::Configure {
            enabled,
            client_id: normalize_client_id(&client_id),
        });
    }

    /// Publishes the currently playing track activity to Discord.
    pub fn set_activity(&self, activity: DiscordActivity) {
        let _ = self.tx.send(RpcCommand::SetActivity(activity));
    }

    /// Clears the active Discord status (e.g. on pause or stop).
    pub fn clear(&self) {
        let _ = self.tx.send(RpcCommand::Clear);
    }

    /// Clears any active status and terminates the background worker thread.
    pub fn shutdown(&self) {
        let _ = self.tx.send(RpcCommand::Shutdown);
    }
}

fn normalize_client_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        DEFAULT_DISCORD_CLIENT_ID.to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[must_use]
pub(crate) fn build_handshake_payload(client_id: &str) -> Value {
    json!({
        "v": 1,
        "client_id": client_id,
    })
}

#[must_use]
pub(crate) fn build_set_activity_payload(
    pid: u32,
    activity: Option<&DiscordActivity>,
    nonce: &str,
) -> Value {
    let activity_json = match activity {
        Some(act) => {
            let mut obj = serde_json::Map::new();
            // Type 2 = Listening ("Слушает ...")
            obj.insert("type".to_owned(), json!(2));
            obj.insert(
                "details".to_owned(),
                json!(truncate_rpc_field(&act.title, 128)),
            );
            obj.insert(
                "state".to_owned(),
                json!(truncate_rpc_field(&act.artist, 128)),
            );

            if let (Some(start), Some(end)) = (act.start_unix_secs, act.end_unix_secs) {
                obj.insert(
                    "timestamps".to_owned(),
                    json!({
                        "start": start,
                        "end": end,
                    }),
                );
            }

            let mut assets = serde_json::Map::new();
            if let Some(url) = &act.artwork_url
                && !url.trim().is_empty()
            {
                assets.insert("large_image".to_owned(), json!(url));
            }
            let large_text = act
                .album
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Dore");
            assets.insert(
                "large_text".to_owned(),
                json!(truncate_rpc_field(large_text, 128)),
            );
            obj.insert("assets".to_owned(), Value::Object(assets));

            Value::Object(obj)
        }
        None => Value::Null,
    };

    json!({
        "cmd": "SET_ACTIVITY",
        "args": {
            "pid": pid,
            "activity": activity_json,
        },
        "nonce": nonce,
    })
}

pub(crate) fn encode_ipc_frame(opcode: u32, payload: &Value) -> Result<Vec<u8>, serde_json::Error> {
    let body = serde_json::to_vec(payload)?;
    let len_u32 = u32::try_from(body.len()).unwrap_or(u32::MAX);
    let mut frame = Vec::with_capacity(8usize.saturating_add(body.len()));
    frame.extend_from_slice(&opcode.to_le_bytes());
    frame.extend_from_slice(&len_u32.to_le_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

fn truncate_rpc_field(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        trimmed.chars().take(max_chars).collect()
    }
}

trait IpcStream: Read + Write {}
impl<T: Read + Write> IpcStream for T {}

fn connect_discord_ipc(client_id: &str) -> Option<Box<dyn IpcStream>> {
    let mut stream = open_raw_ipc_stream()?;
    let handshake = build_handshake_payload(client_id);
    let frame = encode_ipc_frame(IPC_OP_HANDSHAKE, &handshake).ok()?;
    stream.write_all(&frame).ok()?;
    stream.flush().ok()?;

    // Read 8-byte header + payload from Discord handshake response
    let mut hdr = [0u8; 8];
    if stream.read_exact(&mut hdr).is_err() {
        return None;
    }
    let body_len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
    if body_len > 0 && body_len <= 64 * 1024 {
        let mut sink = vec![0u8; body_len];
        let _ = stream.read_exact(&mut sink);
    }

    tracing::debug!(client_id, "connected to Discord Rich Presence IPC");
    Some(stream)
}

#[cfg(target_os = "windows")]
fn open_raw_ipc_stream() -> Option<Box<dyn IpcStream>> {
    for idx in 0..10 {
        let pipe_path = format!(r"\\.\pipe\discord-ipc-{idx}");
        if let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe_path)
        {
            return Some(Box::new(file));
        }
    }
    None
}

#[cfg(any(all(unix, not(target_os = "android"), not(target_os = "ios")), test))]
pub(crate) fn unix_ipc_socket_candidates(
    xdg_runtime_dir: Option<&std::path::Path>,
    tmp_dirs: &[std::path::PathBuf],
) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Some(xdg) = xdg_runtime_dir {
        let subdirs = [
            xdg.to_path_buf(),
            xdg.join("app").join("com.discordapp.Discord"),
            xdg.join("app").join("dev.vencord.Vesktop"),
            xdg.join("snap.discord"),
        ];
        for base in subdirs {
            for idx in 0..10 {
                out.push(base.join(format!("discord-ipc-{idx}")));
            }
        }
    }
    for base in tmp_dirs {
        for idx in 0..10 {
            out.push(base.join(format!("discord-ipc-{idx}")));
        }
    }
    out
}

#[cfg(all(unix, not(target_os = "android"), not(target_os = "ios")))]
fn open_raw_ipc_stream() -> Option<Box<dyn IpcStream>> {
    let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from);
    let tmp_dirs: Vec<std::path::PathBuf> = [
        std::env::var_os("TMPDIR"),
        std::env::var_os("TMP"),
        std::env::var_os("TEMP"),
        Some(std::ffi::OsString::from("/tmp")),
    ]
    .into_iter()
    .flatten()
    .map(std::path::PathBuf::from)
    .collect();

    for sock in unix_ipc_socket_candidates(xdg.as_deref(), &tmp_dirs) {
        if let Ok(stream) = std::os::unix::net::UnixStream::connect(&sock) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            return Some(Box::new(stream));
        }
    }
    None
}

#[cfg(not(any(
    target_os = "windows",
    all(unix, not(target_os = "android"), not(target_os = "ios"))
)))]
fn open_raw_ipc_stream() -> Option<Box<dyn IpcStream>> {
    None
}

fn send_activity_frame(
    stream: &mut Box<dyn IpcStream>,
    activity: Option<&DiscordActivity>,
    nonce_seq: &mut u64,
) -> io::Result<()> {
    *nonce_seq = nonce_seq.saturating_add(1);
    let nonce = format!("dore-rpc-{}", *nonce_seq);
    let payload = build_set_activity_payload(std::process::id(), activity, &nonce);
    let frame = encode_ipc_frame(IPC_OP_FRAME, &payload)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    stream.write_all(&frame)?;
    stream.flush()?;

    let mut hdr = [0u8; 8];
    if stream.read_exact(&mut hdr).is_ok() {
        let body_len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        if body_len > 0 && body_len <= 64 * 1024 {
            let mut sink = vec![0u8; body_len];
            let _ = stream.read_exact(&mut sink);
        }
    }
    Ok(())
}

fn run_worker(rx: mpsc::Receiver<RpcCommand>, mut enabled: bool, mut client_id: String) {
    let mut stream: Option<Box<dyn IpcStream>> = None;
    let mut last_activity: Option<DiscordActivity> = None;
    let mut last_connect_attempt: Option<Instant> = None;
    let mut nonce_seq: u64 = 0;

    while let Ok(cmd) = rx.recv() {
        match cmd {
            RpcCommand::Shutdown => {
                if let Some(ref mut s) = stream {
                    let _ = send_activity_frame(s, None, &mut nonce_seq);
                }
                break;
            }
            RpcCommand::Configure {
                enabled: next_enabled,
                client_id: next_id,
            } => {
                let id_changed = next_id != client_id;
                enabled = next_enabled;
                client_id = next_id;
                if !enabled || id_changed {
                    if let Some(ref mut s) = stream {
                        let _ = send_activity_frame(s, None, &mut nonce_seq);
                    }
                    stream = None;
                    last_connect_attempt = None;
                }
                if !enabled {
                    last_activity = None;
                    continue;
                }
            }
            RpcCommand::SetActivity(act) => {
                if last_activity.as_ref() == Some(&act) && stream.is_some() {
                    continue;
                }
                last_activity = Some(act);
            }
            RpcCommand::Clear => {
                last_activity = None;
                if let Some(ref mut s) = stream
                    && send_activity_frame(s, None, &mut nonce_seq).is_err()
                {
                    stream = None;
                }
                continue;
            }
        }

        if !enabled {
            continue;
        }
        let Some(ref active) = last_activity else {
            continue;
        };

        if stream.is_none() {
            let can_retry = last_connect_attempt.is_none_or(|t| t.elapsed() >= RECONNECT_BACKOFF);
            if !can_retry {
                continue;
            }
            last_connect_attempt = Some(Instant::now());
            stream = connect_discord_ipc(&client_id);
        }

        if let Some(ref mut s) = stream
            && send_activity_frame(s, Some(active), &mut nonce_seq).is_err()
        {
            stream = None;
        }
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn encodes_ipc_frame_with_little_endian_header_and_json_body() {
        let payload = build_handshake_payload("123456789");
        let frame = encode_ipc_frame(IPC_OP_HANDSHAKE, &payload).unwrap();

        assert_eq!(&frame[0..4], &0u32.to_le_bytes());
        let len = u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]) as usize;
        assert_eq!(frame.len(), 8 + len);

        let parsed: Value = serde_json::from_slice(&frame[8..]).unwrap();
        assert_eq!(parsed["v"], 1);
        assert_eq!(parsed["client_id"], "123456789");
    }

    #[test]
    fn builds_listening_activity_payload_with_timestamps_and_artwork() {
        let act = DiscordActivity {
            title: "Midnight Sun".to_owned(),
            artist: "Aurora Borealis".to_owned(),
            album: Some("Northern Lights".to_owned()),
            artwork_url: Some("https://avatars.yandex.net/cover.jpg".to_owned()),
            start_unix_secs: Some(1_700_000_000),
            end_unix_secs: Some(1_700_000_210),
        };
        let payload = build_set_activity_payload(42, Some(&act), "nonce-1");
        assert_eq!(payload["cmd"], "SET_ACTIVITY");
        assert_eq!(payload["args"]["pid"], 42);
        assert_eq!(payload["args"]["activity"]["type"], 2);
        assert_eq!(payload["args"]["activity"]["details"], "Midnight Sun");
        assert_eq!(payload["args"]["activity"]["state"], "Aurora Borealis");
        assert_eq!(
            payload["args"]["activity"]["timestamps"]["start"],
            1_700_000_000
        );
        assert_eq!(
            payload["args"]["activity"]["timestamps"]["end"],
            1_700_000_210
        );
        assert_eq!(
            payload["args"]["activity"]["assets"]["large_image"],
            "https://avatars.yandex.net/cover.jpg"
        );
        assert_eq!(
            payload["args"]["activity"]["assets"]["large_text"],
            "Northern Lights"
        );
    }

    #[test]
    fn builds_clear_activity_payload_with_null_activity() {
        let payload = build_set_activity_payload(42, None, "nonce-2");
        assert_eq!(payload["cmd"], "SET_ACTIVITY");
        assert!(payload["args"]["activity"].is_null());
    }

    #[test]
    fn unix_ipc_candidates_include_flatpak_vesktop_and_snap() {
        let xdg = std::path::Path::new("/run/user/1000");
        let tmps = vec![std::path::PathBuf::from("/tmp")];
        let candidates = unix_ipc_socket_candidates(Some(xdg), &tmps);
        assert!(candidates.contains(&std::path::PathBuf::from("/run/user/1000/discord-ipc-0")));
        assert!(candidates.contains(&std::path::PathBuf::from(
            "/run/user/1000/app/com.discordapp.Discord/discord-ipc-0"
        )));
        assert!(candidates.contains(&std::path::PathBuf::from(
            "/run/user/1000/app/dev.vencord.Vesktop/discord-ipc-0"
        )));
        assert!(candidates.contains(&std::path::PathBuf::from(
            "/run/user/1000/snap.discord/discord-ipc-0"
        )));
        assert!(candidates.contains(&std::path::PathBuf::from("/tmp/discord-ipc-0")));
    }
}
