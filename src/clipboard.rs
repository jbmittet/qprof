//! Best-effort clipboard copy for the terminal UI.
//!
//! OSC 52 is the portable path (and works through SSH when the terminal
//! supports it); native commands cover local macOS/Windows terminals that do
//! not honor OSC 52. No external crate is required.

use anyhow::{Result, anyhow};
use std::io::Write;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyOutcome {
    /// A native clipboard command accepted the text.
    Native,
    /// The OSC 52 terminal clipboard sequence was written.
    Terminal,
}

pub fn copy(text: &str) -> Result<CopyOutcome> {
    if native_copy(text) {
        return Ok(CopyOutcome::Native);
    }

    let mut stdout = std::io::stdout();
    let terminal = stdout
        .write_all(osc52_sequence(text).as_bytes())
        .and_then(|_| stdout.flush());

    match terminal {
        Ok(()) => Ok(CopyOutcome::Terminal),
        Err(error) => Err(anyhow!("writing OSC 52 clipboard sequence: {error}")),
    }
}

fn osc52_sequence(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()))
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let value = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((value >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((value >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((value >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(value & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LinuxClipboardCommand {
    program: &'static str,
    args: &'static [&'static str],
}

const WL_COPY: LinuxClipboardCommand = LinuxClipboardCommand {
    program: "wl-copy",
    args: &[],
};
const XCLIP: LinuxClipboardCommand = LinuxClipboardCommand {
    program: "xclip",
    args: &["-selection", "clipboard", "-in"],
};
const XSEL: LinuxClipboardCommand = LinuxClipboardCommand {
    program: "xsel",
    args: &["--clipboard", "--input"],
};

/// Native backends to try on Linux, in order. Wayland is preferred when both
/// display servers are available; `wl-copy` is still tried on X11-only setups
/// in case a nested Wayland session exposes it.
fn linux_clipboard_commands(wayland: bool, x11: bool) -> [LinuxClipboardCommand; 3] {
    if wayland {
        [WL_COPY, XCLIP, XSEL]
    } else if x11 {
        [XCLIP, XSEL, WL_COPY]
    } else {
        [WL_COPY, XCLIP, XSEL]
    }
}

/// Try a platform clipboard command. The Linux tools fork into the background
/// after taking the selection; the direct child exits, so this does not block
/// the TUI.
fn native_copy(text: &str) -> bool {
    if cfg!(target_os = "macos") {
        return pipe_to("pbcopy", &[], text);
    }
    if cfg!(windows) {
        return pipe_to("clip", &[], text);
    }
    if cfg!(target_os = "linux") {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        let x11 = std::env::var_os("DISPLAY").is_some();
        return linux_clipboard_commands(wayland, x11)
            .into_iter()
            .any(|command| pipe_to(command.program, command.args, text));
    }
    false
}

fn pipe_to(program: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    };
    if stdin.write_all(text.as_bytes()).is_err() {
        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        return false;
    }
    drop(stdin);
    child.wait().is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(base64_encode("✓".as_bytes()), "4pyT");
    }

    #[test]
    fn osc52_wraps_base64() {
        let sequence = osc52_sequence("hello");
        assert_eq!(sequence, "\x1b]52;c;aGVsbG8=\x07");
    }

    #[test]
    fn linux_command_order_follows_display_server() {
        let programs = |commands: [LinuxClipboardCommand; 3]| {
            commands
                .iter()
                .map(|command| command.program)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            programs(linux_clipboard_commands(true, false)),
            vec!["wl-copy", "xclip", "xsel"]
        );
        assert_eq!(
            programs(linux_clipboard_commands(false, true)),
            vec!["xclip", "xsel", "wl-copy"]
        );
        assert_eq!(
            programs(linux_clipboard_commands(true, true)),
            vec!["wl-copy", "xclip", "xsel"]
        );
        assert_eq!(
            programs(linux_clipboard_commands(false, false)),
            vec!["wl-copy", "xclip", "xsel"]
        );

        let commands = linux_clipboard_commands(false, true);
        assert_eq!(commands[0].args, &["-selection", "clipboard", "-in"][..]);
        assert_eq!(commands[1].args, &["--clipboard", "--input"][..]);
    }
}
