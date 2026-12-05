use anyhow::{anyhow, Context, Result};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags};
use rustix::time::Timespec;
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{wl_keyboard, wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use crate::hold::{Due, ScrollHold};
use crate::ipc::{self, Command, BUTTON_STATE_PRESSED};

/// Key repeat settings, used as the default held-scroll rate and delay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RepeatInfo {
    /// Steps per second; 0 disables repeat.
    rate: u32,
    delay_ms: u32,
}

/// Highest repeat rate, in steps per second (matches the CLI's `--rate` cap).
const MAX_RATE: u32 = 1000;

/// Used when the compositor doesn't report key repeat settings.
const FALLBACK_REPEAT: RepeatInfo = RepeatInfo {
    rate: 25,
    delay_ms: 600,
};

/// Longest the daemon blocks in `poll` before re-checking for termination.
const MAX_RECV_TIMEOUT: Duration = Duration::from_millis(200);
const MIN_RECV_TIMEOUT: Duration = Duration::from_millis(1);

/// How long to block in `poll`: until the next hold wake-up, clamped so it
/// never busy-loops and never sleeps past a termination signal for long.
fn recv_timeout(next_wake: Option<Instant>, now: Instant) -> Duration {
    next_wake
        .map_or(MAX_RECV_TIMEOUT, |wake| wake.saturating_duration_since(now))
        .clamp(MIN_RECV_TIMEOUT, MAX_RECV_TIMEOUT)
}

struct State {
    seat: Option<wl_seat::WlSeat>,
    manager: Option<ZwlrVirtualPointerManagerV1>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    repeat: Option<RepeatInfo>,
    /// Cleared once start-up is over, so a later seat capabilities event (a
    /// keyboard being plugged in, say) doesn't fetch another keyboard.
    setting_up: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat =
                        Some(registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(9), qh, ()));
                }
                "zwlr_virtual_pointer_manager_v1" if state.manager.is_none() => {
                    state.manager = Some(registry.bind::<ZwlrVirtualPointerManagerV1, _, _>(
                        name,
                        version.min(2),
                        qh,
                        (),
                    ));
                }
                _ => {}
            }
        }
    }
}

macro_rules! ignore_dispatch {
    ($iface:ty) => {
        impl Dispatch<$iface, ()> for State {
            fn event(
                _: &mut Self,
                _: &$iface,
                _: <$iface as Proxy>::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }
    };
}

ignore_dispatch!(ZwlrVirtualPointerManagerV1);
ignore_dispatch!(ZwlrVirtualPointerV1);

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        // A keyboard is only fetched to read the seat's key repeat settings.
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if state.setting_up
                && caps.contains(wl_seat::Capability::Keyboard)
                && state.keyboard.is_none()
            {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::RepeatInfo { rate, delay } = event {
            state.repeat = Some(RepeatInfo {
                // Same cap as the CLI's --rate; a huge rate would give a zero period.
                rate: rate.clamp(0, MAX_RATE as i32) as u32,
                delay_ms: delay.max(0) as u32,
            });
        }
    }
}

struct Daemon {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    // A single virtual pointer kept for the daemon's lifetime. Creating and
    // destroying one per event makes Hyprland (>= 0.57) treat every event as a
    // device removal, which cancels key repeat for held keybinds.
    pointer: ZwlrVirtualPointerV1,
    start: Instant,
    repeat: RepeatInfo,
    hold: ScrollHold,
}

impl Daemon {
    fn new() -> Result<Self> {
        let conn = Connection::connect_to_env().context("failed to connect to Wayland display")?;
        let display = conn.display();
        let mut queue = conn.new_event_queue::<State>();
        let qh = queue.handle();
        let _registry = display.get_registry(&qh, ());
        let mut state = State {
            seat: None,
            manager: None,
            keyboard: None,
            repeat: None,
            setting_up: true,
        };
        // 1: globals (binds the seat); 2: seat capabilities (gets the keyboard);
        // 3: keyboard keymap and repeat info.
        for _ in 0..3 {
            queue
                .roundtrip(&mut state)
                .context("Wayland roundtrip failed")?;
        }
        // Only the repeat settings were wanted: release the keyboard so the
        // compositor stops sending it keymaps and key events.
        state.setting_up = false;
        if let Some(keyboard) = state.keyboard.take() {
            if keyboard.version() >= 3 {
                keyboard.release();
            }
        }
        let repeat = state.repeat.unwrap_or_else(|| {
            eprintln!("no key repeat info from compositor, using fallback");
            FALLBACK_REPEAT
        });
        eprintln!(
            "key repeat: {} steps/s after {} ms",
            repeat.rate, repeat.delay_ms
        );
        let (Some(seat), Some(manager)) = (state.seat.as_ref(), state.manager.as_ref()) else {
            return Err(anyhow!("virtual pointer manager or seat is unavailable"));
        };
        let pointer = manager.create_virtual_pointer(Some(seat), &qh, ());
        conn.flush().context("failed to flush connection")?;
        Ok(Self {
            conn,
            queue,
            state,
            pointer,
            start: Instant::now(),
            repeat,
            hold: ScrollHold::default(),
        })
    }

    fn time_ms(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    fn flush(&self) -> Result<()> {
        self.conn.flush().context("failed to flush connection")?;
        Ok(())
    }

    /// Handles events already read from the compositor and sends pending
    /// requests. An error means the connection is unusable.
    fn service_wayland(&mut self) -> Result<()> {
        self.queue
            .dispatch_pending(&mut self.state)
            .context("failed to dispatch Wayland events")?;
        self.flush()
    }

    fn emit_scroll(&self, vertical: i32, horizontal: i32) -> Result<()> {
        if vertical == 0 && horizontal == 0 {
            return Ok(());
        }
        let t = self.time_ms();
        let pointer = &self.pointer;
        pointer.axis_source(wl_pointer::AxisSource::Wheel);
        if vertical != 0 {
            pointer.axis_discrete(
                t,
                wl_pointer::Axis::VerticalScroll,
                15.0 * vertical as f64,
                vertical,
            );
        }
        if horizontal != 0 {
            pointer.axis_discrete(
                t,
                wl_pointer::Axis::HorizontalScroll,
                15.0 * horizontal as f64,
                horizontal,
            );
        }
        pointer.frame();
        self.flush()
    }

    fn emit_motion(&self, dx: i32, dy: i32) -> Result<()> {
        let t = self.time_ms();
        let pointer = &self.pointer;
        pointer.motion(t, dx as f64, dy as f64);
        pointer.frame();
        self.flush()
    }

    fn emit_button(&self, button: u32, state: u32) -> Result<()> {
        let t = self.time_ms();
        let pointer = &self.pointer;
        let bs = if state == BUTTON_STATE_PRESSED {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        pointer.button(t, button, bs);
        pointer.frame();
        self.flush()
    }

    fn emit_click(&self, button: u32) -> Result<()> {
        let t = self.time_ms();
        let pointer = &self.pointer;
        pointer.button(t, button, wl_pointer::ButtonState::Pressed);
        pointer.frame();
        pointer.button(t, button, wl_pointer::ButtonState::Released);
        pointer.frame();
        self.flush()
    }

    fn dispatch(&mut self, cmd: Command) -> Result<()> {
        if !matches!(
            cmd,
            Command::ScrollStart { .. } | Command::ScrollStop { .. }
        ) && self.hold.is_active()
        {
            eprintln!("scroll hold cancelled by another command");
            self.hold.cancel();
        }
        match cmd {
            Command::Scroll {
                vertical,
                horizontal,
            } => self.emit_scroll(vertical, horizontal),
            Command::Motion { dx, dy } => self.emit_motion(dx, dy),
            Command::Button { button, state } => self.emit_button(button, state),
            Command::Click { button } => self.emit_click(button),
            Command::ScrollStart {
                vertical,
                horizontal,
                rate,
                delay_ms,
                stamp,
            } => {
                // Cap here too: a hand-made datagram can skip the CLI's check.
                let rate = rate.unwrap_or(self.repeat.rate).min(MAX_RATE);
                let delay = delay_ms.unwrap_or(self.repeat.delay_ms);
                let repeating = self.hold.start(
                    Instant::now(),
                    vertical,
                    horizontal,
                    rate,
                    Duration::from_millis(delay.into()),
                    stamp,
                );
                if repeating {
                    eprintln!(
                        "scroll hold started: {vertical} {horizontal} at {rate} steps/s after {delay} ms"
                    );
                } else {
                    eprintln!("scroll hold not started (tap, stale, or repeat disabled)");
                }
                let result = self.emit_scroll(vertical, horizontal);
                if result.is_err() {
                    self.hold.cancel();
                }
                result
            }
            Command::ScrollStop {
                vertical,
                horizontal,
                stamp,
            } => {
                if self.hold.stop(vertical, horizontal, stamp) {
                    eprintln!("scroll hold stopped");
                }
                Ok(())
            }
        }
    }

    /// Emits a held-scroll step if one is due.
    fn tick(&mut self) {
        match self.hold.due(Instant::now()) {
            Due::Idle => {}
            Due::Step(vertical, horizontal) => {
                if let Err(e) = self.emit_scroll(vertical, horizontal) {
                    eprintln!("scroll hold cancelled: {e:#}");
                    self.hold.cancel();
                }
            }
            Due::Expired => eprintln!("scroll hold expired after {:?}", crate::hold::MAX_HOLD),
        }
    }
}

/// Identifies the file a path refers to, so the daemon only removes a socket
/// file that is still its own.
fn file_id(path: &Path) -> Option<(u64, u64)> {
    std::fs::symlink_metadata(path)
        .ok()
        .map(|m| (m.dev(), m.ino()))
}

/// Reads every queued datagram from the IPC socket and dispatches it.
fn drain_socket(sock: &UnixDatagram, daemon: &mut Daemon, buf: &mut [u8]) -> Result<()> {
    loop {
        match sock.recv(buf) {
            Ok(n) => match ipc::decode(&buf[..n]) {
                Ok(cmd) => {
                    eprintln!("recv: {cmd:?}");
                    if let Err(e) = daemon.dispatch(cmd) {
                        eprintln!("dispatch error: {e:#}");
                    }
                }
                Err(e) => eprintln!("decode error: {e:#}"),
            },
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(anyhow::Error::from(e).context("recv failed")),
        }
    }
}

pub fn run() -> Result<()> {
    let path = ipc::socket_path()?;
    let _ = std::fs::remove_file(&path);
    let sock =
        UnixDatagram::bind(&path).with_context(|| format!("failed to bind {}", path.display()))?;
    sock.set_nonblocking(true)
        .context("failed to make the socket non-blocking")?;
    let sock_id = file_id(&path);

    let terminated = Arc::new(AtomicBool::new(false));
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(sig, terminated.clone())
            .with_context(|| format!("failed to install signal handler for {sig}"))?;
    }

    let mut daemon = Daemon::new()?;
    let mut buf = [0u8; 256];

    // Wait on both the IPC socket and the Wayland connection, so the daemon
    // notices when the compositor goes away instead of failing every command
    // afterwards.
    let result = loop {
        if terminated.load(Ordering::SeqCst) {
            break Ok(());
        }
        daemon.tick();
        if let Err(e) = daemon.service_wayland() {
            break Err(e.context("lost the Wayland connection"));
        }
        // `None` means events are already queued: dispatch them first.
        let Some(guard) = daemon.queue.prepare_read() else {
            continue;
        };
        let timeout = Timespec::try_from(recv_timeout(daemon.hold.next_wake(), Instant::now()))
            .expect("timeout fits in a timespec");
        let mut fds = [
            PollFd::from_borrowed_fd(guard.connection_fd(), PollFlags::IN),
            PollFd::new(&sock, PollFlags::IN),
        ];
        match poll(&mut fds, Some(&timeout)) {
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => break Err(anyhow::Error::from(e).context("poll failed")),
        }
        // Hang-ups and errors show up as non-empty revents too; reading then
        // reports them.
        let wayland_ready = !fds[0].revents().is_empty();
        let sock_ready = !fds[1].revents().is_empty();
        if wayland_ready {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => break Err(anyhow::Error::from(e).context("lost the Wayland connection")),
            }
        } else {
            drop(guard);
        }
        if sock_ready {
            if let Err(e) = drain_socket(&sock, &mut daemon, &mut buf) {
                break Err(e);
            }
        }
    };

    daemon.pointer.destroy();
    let _ = daemon.flush();
    // A daemon started since (after a compositor restart, say) may have
    // replaced the socket file: leave that one alone.
    if sock_id.is_some() && file_id(&path) == sock_id {
        let _ = std::fs::remove_file(&path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{recv_timeout, MAX_RECV_TIMEOUT, MIN_RECV_TIMEOUT};
    use std::time::{Duration, Instant};

    #[test]
    fn recv_timeout_clamps() {
        let now = Instant::now();
        assert_eq!(recv_timeout(None, now), MAX_RECV_TIMEOUT);
        assert_eq!(recv_timeout(Some(now), now), MIN_RECV_TIMEOUT);
        assert_eq!(
            recv_timeout(Some(now - Duration::from_millis(5)), now),
            MIN_RECV_TIMEOUT
        );
        assert_eq!(
            recv_timeout(Some(now + Duration::from_millis(25)), now),
            Duration::from_millis(25)
        );
        assert_eq!(
            recv_timeout(Some(now + Duration::from_secs(5)), now),
            MAX_RECV_TIMEOUT
        );
    }
}
