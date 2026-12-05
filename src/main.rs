mod client;
mod daemon;
mod hold;
mod ipc;

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};

use ipc::{Command as IpcCommand, BUTTON_STATE_PRESSED, BUTTON_STATE_RELEASED};

// linux/input-event-codes.h
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

#[derive(Parser)]
#[command(name = "wlptrctl", about = "Wayland virtual pointer control")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ButtonAction {
    Press,
    Release,
    Click,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrollAction {
    Start,
    Stop,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Run the Wayland-side daemon.
    Daemon,
    /// Emit discrete scroll wheel steps, or start/stop a held scroll.
    ///
    /// With no action, scrolls once. `start` scrolls once and then repeats
    /// until a matching `stop` (bind it to key press and key release); `0 0 stop`
    /// stops any held scroll.
    #[command(allow_negative_numbers = true)]
    Scroll {
        vertical: i32,
        horizontal: i32,
        #[arg(value_parser = parse_scroll_action)]
        action: Option<ScrollAction>,
        /// Repeat rate in steps per second (only with `start`; defaults to the
        /// keyboard repeat rate).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1000))]
        rate: Option<u32>,
        /// Delay before repeating, in milliseconds (only with `start`; defaults
        /// to the keyboard repeat delay).
        #[arg(long, value_parser = clap::value_parser!(u32).range(0..=5000))]
        delay: Option<u32>,
    },
    /// Move the virtual pointer by a relative offset.
    #[command(allow_negative_numbers = true)]
    Move { dx: i32, dy: i32 },
    /// Press, release, or click a button (left/right/middle or a numeric code).
    Button {
        button: String,
        #[arg(value_parser = parse_button_action)]
        action: ButtonAction,
    },
}

fn parse_button(arg: &str) -> Result<u32> {
    Ok(match arg {
        "left" => BTN_LEFT,
        "right" => BTN_RIGHT,
        "middle" => BTN_MIDDLE,
        other => other
            .parse::<u32>()
            .map_err(|_| anyhow!("invalid button: {arg}"))?,
    })
}

fn parse_button_action(arg: &str) -> Result<ButtonAction, String> {
    match arg {
        "press" => Ok(ButtonAction::Press),
        "release" => Ok(ButtonAction::Release),
        "click" => Ok(ButtonAction::Click),
        _ => Err("button action must be 'press', 'release', or 'click'".into()),
    }
}

fn parse_scroll_action(arg: &str) -> Result<ScrollAction, String> {
    match arg {
        "start" => Ok(ScrollAction::Start),
        "stop" => Ok(ScrollAction::Stop),
        _ => Err("scroll action must be 'start' or 'stop'".into()),
    }
}

/// Maps a client subcommand to the IPC command to send, if any. `stamp` is the
/// client's monotonic timestamp, used to order press and release.
fn to_command(cmd: Cmd, stamp: u64) -> Result<Option<IpcCommand>> {
    Ok(match cmd {
        Cmd::Daemon => None,
        Cmd::Scroll {
            vertical,
            horizontal,
            action,
            rate,
            delay,
        } => {
            if action != Some(ScrollAction::Start) && (rate.is_some() || delay.is_some()) {
                return Err(anyhow!("--rate and --delay are only valid with 'start'"));
            }
            match action {
                None if vertical == 0 && horizontal == 0 => None,
                None => Some(IpcCommand::Scroll {
                    vertical,
                    horizontal,
                }),
                Some(ScrollAction::Start) => {
                    if vertical == 0 && horizontal == 0 {
                        return Err(anyhow!("cannot start a scroll with no direction"));
                    }
                    Some(IpcCommand::ScrollStart {
                        vertical,
                        horizontal,
                        rate,
                        delay_ms: delay,
                        stamp,
                    })
                }
                Some(ScrollAction::Stop) => Some(IpcCommand::ScrollStop {
                    vertical,
                    horizontal,
                    stamp,
                }),
            }
        }
        Cmd::Move { dx, dy } => {
            if dx == 0 && dy == 0 {
                None
            } else {
                Some(IpcCommand::Motion { dx, dy })
            }
        }
        Cmd::Button { button, action } => {
            let button = parse_button(&button)?;
            Some(match action {
                ButtonAction::Press => IpcCommand::Button {
                    button,
                    state: BUTTON_STATE_PRESSED,
                },
                ButtonAction::Release => IpcCommand::Button {
                    button,
                    state: BUTTON_STATE_RELEASED,
                },
                ButtonAction::Click => IpcCommand::Click { button },
            })
        }
    })
}

fn main() -> Result<()> {
    // Taken first, to keep the gap between the key event and the stamp small:
    // press and release run as separate processes and must stay in order.
    let stamp = ipc::monotonic_stamp();
    let cli = Cli::parse();
    if let Cmd::Daemon = cli.cmd {
        return daemon::run();
    }
    match to_command(cli.cmd, stamp)? {
        Some(cmd) => client::send(&cmd),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{to_command, ButtonAction, Cli, Cmd, IpcCommand, ScrollAction};
    use clap::Parser;

    fn command(args: &[&str]) -> anyhow::Result<Option<IpcCommand>> {
        let cli = Cli::try_parse_from(args).map_err(anyhow::Error::from)?;
        to_command(cli.cmd, 7)
    }

    #[test]
    fn parses_one_shot_scroll() {
        let cli = Cli::try_parse_from(["wlptrctl", "scroll", "1", "0"]).unwrap();
        match cli.cmd {
            Cmd::Scroll { action, .. } => assert_eq!(action, None),
            other => panic!("expected scroll command, got {other:?}"),
        }
        assert_eq!(
            command(&["wlptrctl", "scroll", "1", "0"]).unwrap(),
            Some(IpcCommand::Scroll {
                vertical: 1,
                horizontal: 0
            })
        );
        assert_eq!(command(&["wlptrctl", "scroll", "0", "0"]).unwrap(), None);
    }

    #[test]
    fn parses_scroll_start_with_rate_and_delay() {
        let cli = Cli::try_parse_from([
            "wlptrctl", "scroll", "-1", "0", "start", "--rate", "20", "--delay", "300",
        ])
        .unwrap();
        match &cli.cmd {
            Cmd::Scroll { action, .. } => assert_eq!(*action, Some(ScrollAction::Start)),
            other => panic!("expected scroll command, got {other:?}"),
        }
        assert_eq!(
            to_command(cli.cmd, 7).unwrap(),
            Some(IpcCommand::ScrollStart {
                vertical: -1,
                horizontal: 0,
                rate: Some(20),
                delay_ms: Some(300),
                stamp: 7,
            })
        );
    }

    #[test]
    fn parses_wildcard_scroll_stop() {
        assert_eq!(
            command(&["wlptrctl", "scroll", "0", "0", "stop"]).unwrap(),
            Some(IpcCommand::ScrollStop {
                vertical: 0,
                horizontal: 0,
                stamp: 7,
            })
        );
    }

    #[test]
    fn rejects_invalid_scroll_action() {
        assert!(Cli::try_parse_from(["wlptrctl", "scroll", "1", "0", "hold"]).is_err());
    }

    #[test]
    fn rejects_zero_rate() {
        assert!(
            Cli::try_parse_from(["wlptrctl", "scroll", "1", "0", "start", "--rate", "0"]).is_err()
        );
    }

    #[test]
    fn rejects_delay_above_cap() {
        assert!(
            Cli::try_parse_from(["wlptrctl", "scroll", "1", "0", "start", "--delay", "5001"])
                .is_err()
        );
    }

    #[test]
    fn rejects_rate_or_delay_without_start() {
        assert!(command(&["wlptrctl", "scroll", "1", "0", "--rate", "20"]).is_err());
        assert!(command(&["wlptrctl", "scroll", "1", "0", "stop", "--delay", "20"]).is_err());
    }

    #[test]
    fn rejects_start_without_direction() {
        assert!(command(&["wlptrctl", "scroll", "0", "0", "start"]).is_err());
    }

    #[test]
    fn parses_move_command() {
        let cli = Cli::try_parse_from(["wlptrctl", "move", "-10", "25"]).unwrap();
        match cli.cmd {
            Cmd::Move { dx, dy } => {
                assert_eq!(dx, -10);
                assert_eq!(dy, 25);
            }
            other => panic!("expected move command, got {other:?}"),
        }
    }

    #[test]
    fn parses_button_click_command() {
        let cli = Cli::try_parse_from(["wlptrctl", "button", "274", "click"]).unwrap();
        match cli.cmd {
            Cmd::Button { button, action } => {
                assert_eq!(button, "274");
                assert_eq!(action, ButtonAction::Click);
            }
            other => panic!("expected button command, got {other:?}"),
        }
    }

    #[test]
    fn rejects_old_motion_command() {
        assert!(Cli::try_parse_from(["wlptrctl", "motion", "1", "2"]).is_err());
    }

    #[test]
    fn rejects_old_click_command() {
        assert!(Cli::try_parse_from(["wlptrctl", "click", "left"]).is_err());
    }

    #[test]
    fn rejects_invalid_button_action() {
        assert!(Cli::try_parse_from(["wlptrctl", "button", "left", "hold"]).is_err());
    }
}
