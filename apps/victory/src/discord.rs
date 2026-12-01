//! Native Discord activity over the desktop client's local RPC pipe.

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

victory_core::launch_var!("VICTORY_DISCORD_APP_ID", "", "The Discord application id for rich presence (unset: none)");
victory_core::launch_var!("VICTORY_DISCORD_HOVER", "", "Rich presence: the image's hover text");
victory_core::launch_var!("VICTORY_DISCORD_IMAGE", "", "Rich presence: the image's key");

pub(crate) fn start() {
    let Some(id) = std::env::var("VICTORY_DISCORD_APP_ID")
        .ok()
        .and_then(|id| id.trim().parse::<u64>().ok())
        .filter(|id| *id != 0)
    else {
        return;
    };
    let assets = assets(
        std::env::var("VICTORY_DISCORD_IMAGE").ok().as_deref(),
        std::env::var("VICTORY_DISCORD_HOVER").ok().as_deref(),
    );
    let _ = std::thread::Builder::new()
        .name("victory-discord".into())
        .spawn(move || {
            let started = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            loop {
                let pipe = (0..10).find_map(|index| {
                    OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(format!(r"\\.\pipe\discord-ipc-{index}"))
                        .ok()
                });
                if let Some(pipe) = pipe {
                    let _ = presence(pipe, id, std::process::id(), started, &assets);
                }
                std::thread::sleep(Duration::from_secs(5));
            }
        });
}

/// The activity's image (an asset key of the application or an https link)
/// and the text shown when the pointer is over it, as a JSON field after
/// `timestamps`; empty without both, since the text needs an image.
fn assets(image: Option<&str>, hover: Option<&str>) -> String {
    let clean = |text: Option<&str>, most: usize| {
        let text = text?.trim();
        (text.len() >= 2 && text.len() <= most && text.bytes().all(|b| (b' '..=b'~').contains(&b) && b != b'"' && b != b'\\'))
            .then(|| text.to_owned())
    };
    match (clean(image, 256), clean(hover, 128)) {
        (Some(image), Some(hover)) => format!(r#","assets":{{"large_image":"{image}","large_text":"{hover}"}}"#),
        _ => String::new(),
    }
}

fn presence(
    mut pipe: impl Read + Write,
    id: u64,
    pid: u32,
    started: u64,
    assets: &str,
) -> io::Result<()> {
    let handshake = format!(r#"{{"v":1,"client_id":"{id}"}}"#);
    send(&mut pipe, 0, handshake.as_bytes())?;
    let (opcode, _) = receive(&mut pipe)?;
    if opcode != 1 {
        return Ok(());
    }

    let activity = format!(
        r#"{{"cmd":"SET_ACTIVITY","args":{{"pid":{pid},"activity":{{"type":0,"timestamps":{{"start":{started}}}{assets}}}}},"nonce":"victory-activity"}}"#
    );
    send(&mut pipe, 1, activity.as_bytes())?;
    loop {
        match receive(&mut pipe)? {
            (2, _) => return Ok(()),
            (3, payload) => send(&mut pipe, 4, &payload)?,
            _ => {}
        }
    }
}

fn send(pipe: &mut impl Write, opcode: u32, payload: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(8 + payload.len());
    frame.extend_from_slice(&opcode.to_le_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    pipe.write_all(&frame)
}

fn receive(pipe: &mut impl Read) -> io::Result<(u32, Vec<u8>)> {
    let mut opcode = [0; 4];
    let mut length = [0; 4];
    pipe.read_exact(&mut opcode)?;
    pipe.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Discord RPC frame too large",
        ));
    }
    let mut payload = vec![0; length];
    pipe.read_exact(&mut payload)?;
    Ok((u32::from_le_bytes(opcode), payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn hover_text_needs_an_image_and_plain_text() {
        assert_eq!(assets(None, Some("Playing on Mangrove")), "");
        assert_eq!(assets(Some("icon"), None), "");
        assert_eq!(assets(Some("icon"), Some("a \"quote\"")), "");
        assert_eq!(assets(Some("ic\\on"), Some("text")), "");
        assert_eq!(assets(Some("icon"), Some(&"x".repeat(129))), "");
    }

    #[test]
    fn presence_sends_handshake_activity_and_pong() {
        struct Pipe {
            incoming: Cursor<Vec<u8>>,
            outgoing: Vec<u8>,
        }

        impl Read for Pipe {
            fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
                self.incoming.read(data)
            }
        }

        impl Write for Pipe {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.outgoing.write(data)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut incoming = Vec::new();
        send(&mut incoming, 1, br#"{"evt":"READY"}"#).unwrap();
        send(&mut incoming, 3, b"ping").unwrap();
        send(&mut incoming, 2, b"").unwrap();
        let mut pipe = Pipe {
            incoming: Cursor::new(incoming),
            outgoing: Vec::new(),
        };
        let assets = assets(Some("icon"), Some("Playing on Mangrove"));
        presence(&mut pipe, 123, 456, 789, &assets).unwrap();

        let mut outgoing = Cursor::new(pipe.outgoing);
        assert_eq!(
            receive(&mut outgoing).unwrap(),
            (0, br#"{"v":1,"client_id":"123"}"#.to_vec())
        );
        assert_eq!(
            receive(&mut outgoing).unwrap(),
            (1, br#"{"cmd":"SET_ACTIVITY","args":{"pid":456,"activity":{"type":0,"timestamps":{"start":789},"assets":{"large_image":"icon","large_text":"Playing on Mangrove"}}},"nonce":"victory-activity"}"#.to_vec())
        );
        assert_eq!(receive(&mut outgoing).unwrap(), (4, b"ping".to_vec()));
    }
}
