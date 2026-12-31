//! Hyprland window control for the MiniPlayer.
//!
//! A Wayland app can only ask for a size, and Hyprland ignores that for a tiled window. It also
//! has no always-on-top request. So on Hyprland the MiniPlayer would stay a full tile and its pin
//! would do nothing. Here Lyra asks Hyprland itself, over its command socket, to float the window
//! at the MiniPlayer's size, pin it while "Keep on top" is on, and tile it again afterwards.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

/// How long Hyprland gets to answer one command.
const TIMEOUT: Duration = Duration::from_millis(250);
/// How often [`MiniWindow::sync`] asks to be called again before it gives up.
const MAX_TRIES: u8 = 60;
/// How long to wait before the next try.
pub const RETRY_AFTER: Duration = Duration::from_millis(50);

/// What the MiniPlayer wants of its window: a size in logical points, and whether to pin it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Want {
    pub size: (i32, i32),
    pub on_top: bool,
}

impl Want {
    pub fn new(size: (f32, f32), on_top: bool) -> Self {
        Self {
            size: (size.0.round() as i32, size.1.round() as i32),
            on_top,
        }
    }
}

/// Lyra's window as Hyprland lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Window {
    address: String,
    floating: bool,
    pinned: bool,
    size: (i32, i32),
}

impl Window {
    fn matches(&self, want: Want) -> bool {
        self.floating
            && self.pinned == want.on_top
            && (self.size.0 - want.size.0).abs() <= 1
            && (self.size.1 - want.size.1).abs() <= 1
    }
}

/// Keeps Hyprland's window in step with the MiniPlayer.
#[derive(Debug, Default)]
pub struct MiniWindow {
    /// What Hyprland last had in place. `None` outside the MiniPlayer.
    applied: Option<Want>,
    /// The MiniPlayer has taken the window over, and `was_floating` is set.
    entered: bool,
    /// The window floated before the MiniPlayer took it, so it stays floating afterwards.
    was_floating: bool,
    tries: u8,
}

impl MiniWindow {
    /// Moves the window towards `want` (`None` outside the MiniPlayer). Returns true when it
    /// should be called again after [`RETRY_AFTER`]: the window is not listed yet, or Hyprland
    /// has not caught up with a size limit Lyra just changed.
    pub fn sync(&mut self, want: Option<Want>) -> bool {
        if self.applied == want && (want.is_some() || !self.entered) {
            return false;
        }
        let Some(socket) = socket() else {
            return false;
        };
        let pid = std::process::id();
        let Some(want) = want else {
            if let Some(win) = own_window(&socket, pid) {
                leave(&socket, &win, self.was_floating);
            }
            *self = Self::default();
            return false;
        };
        let Some(win) = own_window(&socket, pid) else {
            return self.retry(want);
        };
        if !self.entered {
            self.entered = true;
            self.was_floating = win.floating;
        }
        if self.applied.is_some() && !win.floating {
            // Tiled by hand since the MiniPlayer opened: leave it where the user put it.
            self.applied = Some(want);
            self.tries = 0;
            return false;
        }
        apply(&socket, &win, want);
        if own_window(&socket, pid).is_some_and(|now| now.matches(want)) {
            self.applied = Some(want);
            self.tries = 0;
            return false;
        }
        self.retry(want)
    }

    fn retry(&mut self, want: Want) -> bool {
        self.tries += 1;
        if self.tries < MAX_TRIES {
            return true;
        }
        log::warn!("hyprland: the MiniPlayer window did not reach {want:?}");
        self.applied = Some(want);
        self.tries = 0;
        false
    }
}

fn apply(socket: &PathBuf, win: &Window, want: Want) {
    let w = format!("address:{}", win.address);
    let (width, height) = want.size;
    if !win.floating {
        dispatch(
            socket,
            &format!(r#"hl.dsp.window.float({{ window = "{w}", action = "on" }})"#),
            &format!("setfloating {w}"),
        );
    }
    if win.size != want.size {
        dispatch(
            socket,
            &format!(
                r#"hl.dsp.window.resize({{ window = "{w}", x = {width}, y = {height}, relative = false }})"#
            ),
            &format!("resizewindowpixel exact {width} {height},{w}"),
        );
    }
    if win.pinned != want.on_top {
        set_pinned(socket, &w, want.on_top);
        if want.on_top {
            dispatch(
                socket,
                &format!(r#"hl.dsp.window.alter_zorder({{ window = "{w}", mode = "top" }})"#),
                &format!("alterzorder top,{w}"),
            );
        }
    }
}

fn leave(socket: &PathBuf, win: &Window, was_floating: bool) {
    let w = format!("address:{}", win.address);
    if win.pinned {
        set_pinned(socket, &w, false);
    }
    if win.floating && !was_floating {
        dispatch(
            socket,
            &format!(r#"hl.dsp.window.float({{ window = "{w}", action = "off" }})"#),
            &format!("settiled {w}"),
        );
    }
}

/// Call only when the pin has to change: the older command can only toggle it.
fn set_pinned(socket: &PathBuf, window: &str, on: bool) {
    let action = if on { "on" } else { "off" };
    dispatch(
        socket,
        &format!(r#"hl.dsp.window.pin({{ window = "{window}", action = "{action}" }})"#),
        &format!("pin {window}"),
    );
}

/// Runs a dispatcher: as Lua, which Hyprland takes since its config became Lua, and failing
/// that in the older form.
fn dispatch(socket: &PathBuf, lua: &str, legacy: &str) {
    if request(socket, &format!("/dispatch {lua}")).is_some_and(|r| r.trim() == "ok") {
        return;
    }
    match request(socket, &format!("/dispatch {legacy}")) {
        Some(r) if r.trim() == "ok" => {}
        other => log::debug!("hyprland: `{legacy}` failed: {other:?}"),
    }
}

fn own_window(socket: &PathBuf, pid: u32) -> Option<Window> {
    find_window(&request(socket, "j/clients")?, pid)
}

fn find_window(clients: &str, pid: u32) -> Option<Window> {
    let clients: serde_json::Value = serde_json::from_str(clients).ok()?;
    clients.as_array()?.iter().find_map(|c| {
        if c["pid"].as_u64()? != u64::from(pid) || c["mapped"].as_bool() == Some(false) {
            return None;
        }
        Some(Window {
            address: c["address"].as_str()?.to_owned(),
            floating: c["floating"].as_bool()?,
            pinned: c["pinned"].as_bool().unwrap_or(false),
            size: (c["size"][0].as_i64()? as i32, c["size"][1].as_i64()? as i32),
        })
    })
}

/// Hyprland's command socket, when Lyra runs under Hyprland.
fn socket() -> Option<PathBuf> {
    let instance = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = PathBuf::from(runtime)
        .join("hypr")
        .join(instance)
        .join(".socket.sock");
    path.exists().then_some(path)
}

fn request(socket: &PathBuf, command: &str) -> Option<String> {
    let mut stream = UnixStream::connect(socket).ok()?;
    stream.set_read_timeout(Some(TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(TIMEOUT)).ok()?;
    stream.write_all(command.as_bytes()).ok()?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).ok()?;
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENTS: &str = r#"[
        {"address": "0x1", "mapped": true, "at": [0, 0], "size": [900, 700],
         "floating": false, "pinned": false, "pid": 10, "class": "foot"},
        {"address": "0x2", "mapped": true, "at": [586, 337], "size": [340, 341],
         "floating": true, "pinned": true, "pid": 20, "class": "lyra"}
    ]"#;

    #[test]
    fn finds_the_window_by_process() {
        let win = find_window(CLIENTS, 20).expect("lyra's window");
        assert_eq!(win.address, "0x2");
        assert!(win.floating && win.pinned);
        assert_eq!(win.size, (340, 341));
        assert!(find_window(CLIENTS, 30).is_none());
        assert!(find_window("not json", 20).is_none());
    }

    #[test]
    fn a_window_matches_when_floating_at_the_size_and_pin_wanted() {
        let win = find_window(CLIENTS, 20).expect("lyra's window");
        assert!(win.matches(Want::new((340.0, 340.0), true)));
        assert!(!win.matches(Want::new((340.0, 340.0), false)));
        assert!(!win.matches(Want::new((340.0, 580.0), true)));
        let tiled = find_window(CLIENTS, 10).expect("the tiled window");
        assert!(!tiled.matches(Want::new((900.0, 700.0), false)));
    }

    #[test]
    fn nothing_to_do_outside_the_miniplayer() {
        let mut win = MiniWindow::default();
        assert!(!win.sync(None));
        assert!(!win.entered);
    }
}
