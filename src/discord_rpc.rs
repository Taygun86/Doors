use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DOORS_DISCORD_CLIENT_ID: &str = "1579158658095255583";

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;

/// Keeps a Discord Rich Presence IPC session alive showing "Playing Doors" while
/// a hidden game is running, and clears the activity automatically on drop.
pub struct DiscordPresenceGuard {
    stream: UnixStream,
}

impl DiscordPresenceGuard {
    /// Connect to a running local Discord client (native, Flatpak, or Snap) and set
    /// the Rich Presence activity to "Doors". Returns `None` silently if Discord is not running.
    pub fn start_doors_presence() -> Option<Self> {
        let mut stream = connect_discord_ipc()?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

        let handshake = serde_json::json!({
            "v": 1,
            "client_id": DOORS_DISCORD_CLIENT_ID,
        });
        send_packet(&mut stream, OP_HANDSHAKE, &handshake.to_string()).ok()?;
        let _ = read_packet(&mut stream).ok()?;

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let set_activity = serde_json::json!({
            "cmd": "SET_ACTIVITY",
            "args": {
                "pid": std::process::id(),
                "activity": {
                    "timestamps": {
                        "start": now_secs,
                    },
                    "assets": {
                        "large_image": "doors",
                        "large_text": "Doors",
                    }
                }
            },
            "nonce": format!("doors-set-{}", now_secs),
        });
        send_packet(&mut stream, OP_FRAME, &set_activity.to_string()).ok()?;
        let _ = read_packet(&mut stream);

        Some(Self { stream })
    }
}

impl Drop for DiscordPresenceGuard {
    fn drop(&mut self) {
        let clear = serde_json::json!({
            "cmd": "SET_ACTIVITY",
            "args": {
                "pid": std::process::id(),
            },
            "nonce": "doors-clear",
        });
        let _ = send_packet(&mut self.stream, OP_FRAME, &clear.to_string());
        let _ = send_packet(&mut self.stream, OP_CLOSE, "{}");
    }
}

fn connect_discord_ipc() -> Option<UnixStream> {
    let mut bases: Vec<PathBuf> = Vec::new();
    for var in ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"] {
        if let Ok(val) = std::env::var(var) {
            if !val.trim().is_empty() {
                let p = PathBuf::from(val);
                if !bases.contains(&p) {
                    bases.push(p);
                }
            }
        }
    }
    let tmp = PathBuf::from("/tmp");
    if !bases.contains(&tmp) {
        bases.push(tmp);
    }

    let subdirs = ["", "app/com.discordapp.Discord", "snap.discord"];

    for base in &bases {
        for sub in &subdirs {
            for idx in 0..10 {
                let path = if sub.is_empty() {
                    base.join(format!("discord-ipc-{idx}"))
                } else {
                    base.join(sub).join(format!("discord-ipc-{idx}"))
                };
                if let Ok(stream) = UnixStream::connect(&path) {
                    return Some(stream);
                }
            }
        }
    }
    None
}

fn send_packet(stream: &mut UnixStream, opcode: u32, payload: &str) -> std::io::Result<()> {
    let bytes = payload.as_bytes();
    let mut header = [0u8; 8];
    header[0..4].copy_from_slice(&opcode.to_le_bytes());
    header[4..8].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
    stream.write_all(&header)?;
    stream.write_all(bytes)?;
    stream.flush()
}

fn read_packet(stream: &mut UnixStream) -> std::io::Result<(u32, String)> {
    let mut header = [0u8; 8];
    stream.read_exact(&mut header)?;
    let opcode = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if len > 1024 * 1024 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Discord IPC packet too large",
        ));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    Ok((opcode, String::from_utf8_lossy(&buf).into_owned()))
}
