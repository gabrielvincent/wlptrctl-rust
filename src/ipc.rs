use anyhow::{anyhow, Context, Result};
use rkyv::{Archive, Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, PartialEq, Archive, Serialize, Deserialize)]
#[rkyv(compare(PartialEq))]
pub enum Command {
    Scroll {
        vertical: i32,
        horizontal: i32,
    },
    Motion {
        dx: i32,
        dy: i32,
    },
    Button {
        button: u32,
        state: u32,
    },
    Click {
        button: u32,
    },
    /// Start a held scroll: one step now, then repeat until stopped.
    /// `rate` (steps/s) and `delay_ms` default to the seat's key repeat.
    ScrollStart {
        vertical: i32,
        horizontal: i32,
        rate: Option<u32>,
        delay_ms: Option<u32>,
        stamp: u64,
    },
    /// Stop a held scroll in this direction (`0 0` stops any).
    ScrollStop {
        vertical: i32,
        horizontal: i32,
        stamp: u64,
    },
}

pub const BUTTON_STATE_RELEASED: u32 = 0;
pub const BUTTON_STATE_PRESSED: u32 = 1;

/// `CLOCK_MONOTONIC` in nanoseconds, used to order press and release commands
/// sent by separate client processes.
pub fn monotonic_stamp() -> u64 {
    let ts = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

pub fn socket_path() -> Result<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("XDG_RUNTIME_DIR is not set"))?;
    Ok(PathBuf::from(dir).join("wlptrctl.sock"))
}

pub fn encode(cmd: &Command) -> Result<Vec<u8>> {
    rkyv::to_bytes::<rkyv::rancor::Error>(cmd)
        .map(Vec::from)
        .context("failed to encode command")
}

pub fn decode(buf: &[u8]) -> Result<Command> {
    // The archived root needs 8-byte alignment (because of the u64 stamps) and
    // rkyv's validation rejects misaligned input, so copy into an aligned buffer.
    let mut aligned = rkyv::util::AlignedVec::<16>::with_capacity(buf.len());
    aligned.extend_from_slice(buf);
    rkyv::from_bytes::<Command, rkyv::rancor::Error>(&aligned).context("failed to decode command")
}

#[cfg(test)]
mod tests {
    use super::{decode, encode, Command, BUTTON_STATE_PRESSED};

    #[test]
    fn command_round_trips_through_rkyv() {
        let commands = [
            Command::Scroll {
                vertical: 1,
                horizontal: -1,
            },
            Command::Motion { dx: 50, dy: -25 },
            Command::Button {
                button: 0x110,
                state: BUTTON_STATE_PRESSED,
            },
            Command::Click { button: 0x112 },
            Command::ScrollStart {
                vertical: -1,
                horizontal: 0,
                rate: Some(20),
                delay_ms: Some(300),
                stamp: 123_456_789_012,
            },
            Command::ScrollStart {
                vertical: 0,
                horizontal: 1,
                rate: None,
                delay_ms: None,
                stamp: u64::MAX,
            },
            Command::ScrollStop {
                vertical: 0,
                horizontal: 0,
                stamp: 42,
            },
        ];

        for command in commands {
            let encoded = encode(&command).unwrap();
            let decoded = decode(&encoded).unwrap();
            assert_eq!(decoded, command);
        }
    }

    #[test]
    fn decodes_from_misaligned_slice() {
        let command = Command::ScrollStart {
            vertical: 1,
            horizontal: 0,
            rate: Some(40),
            delay_ms: None,
            stamp: 987_654_321,
        };
        let encoded = encode(&command).unwrap();
        let mut buf = vec![0u8; encoded.len() + 1];
        buf[1..].copy_from_slice(&encoded);
        assert_eq!(decode(&buf[1..]).unwrap(), command);
    }

    #[test]
    fn monotonic_stamp_increases() {
        let a = super::monotonic_stamp();
        let b = super::monotonic_stamp();
        assert!(a > 0 && b >= a);
    }
}
