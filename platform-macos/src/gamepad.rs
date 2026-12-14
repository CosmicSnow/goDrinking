//! OpenJoystickDriver 0.8: one `virtual feed` process per authorized player.
//! OJD owns the HID entitlement. No socket grants, tokens or shell commands.
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::{net::UnixStream, process::CommandExt};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const OJD: &str = "/Applications/OpenJoystickDriver.app/Contents/MacOS/OpenJoystickDriver";

pub fn available() -> bool {
    std::path::Path::new(OJD).is_file()
}

fn command() -> Command {
    let mut cmd = Command::new(OJD);
    // The signed application selects its documented CLI by argv[0].
    cmd.arg0("ojd")
        .arg("--no-input")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

fn service(action: &str, timeout: &str) -> io::Result<()> {
    if command()
        .args(["--timeout", timeout, "service", action])
        .stdin(Stdio::null())
        .status()?
        .success()
    {
        Ok(())
    } else {
        Err(io::ErrorKind::NotConnected.into())
    }
}

/// Readiness probe only. This must not start a stopped service.
pub fn check_service() -> io::Result<()> {
    service("wait", "0.5")
}

/// Called only for a specific authorized watch, outside the input worker's
/// short action deadline. `service start` launches in the background and waits.
pub fn ensure_service() -> io::Result<()> {
    static START: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = START.lock().map_err(|_| io::ErrorKind::Other)?;
    check_service().or_else(|_| service("start", "5"))
}

// W3C standard layout, checked against OJD `virtual export-mapping`.
// The only strings emitted are fixed names; all variable data is numeric.
fn frame(buttons: u32, axes: [i16; 4], triggers: [u16; 2]) -> String {
    const BUTTONS: [(u32, &str); 11] = [
        (0, "South"),
        (1, "East"),
        (2, "West"),
        (3, "North"),
        (4, "LeftShoulder"),
        (5, "RightShoulder"),
        (8, "Back"),
        (9, "Start"),
        (10, "LeftStickClick"),
        (11, "RightStickClick"),
        (16, "Guide"),
    ];
    const DPAD: [(u32, &str); 4] = [
        (12, "DpadUp"),
        (13, "DpadDown"),
        (14, "DpadLeft"),
        (15, "DpadRight"),
    ];
    let mut line = String::with_capacity(340);
    for (prefix, controls) in [
        ("{\"buttons\":[", BUTTONS.as_slice()),
        ("],\"dpad\":[", DPAD.as_slice()),
    ] {
        line.push_str(prefix);
        for &(bit, name) in controls {
            if buttons & (1 << bit) != 0 {
                if !line.ends_with('[') {
                    line.push(',');
                }
                line.push('"');
                line.push_str(name);
                line.push('"');
            }
        }
    }
    let [lx, ly, rx, ry] = axes.map(|v| (v as f32 / 32767.0).clamp(-1.0, 1.0));
    let [lt, rt] = triggers.map(|v| (v as f32 / 32767.0).min(1.0));
    use std::fmt::Write;
    writeln!(line, r#"],"axes":{{"LeftStickX":{lx},"LeftStickY":{ly},"RightStickX":{rx},"RightStickY":{ry},"LeftTrigger":{lt},"RightTrigger":{rt}}}}}"#).unwrap();
    line
}

pub struct Slot {
    child: Child,
    input: UnixStream,
}

impl Slot {
    pub fn open() -> io::Result<Self> {
        let (input, peer) = UnixStream::pair()?;
        input.set_write_timeout(Some(Duration::from_millis(40)))?;
        let child = command()
            .args(["virtual", "feed", "--as", "game-controller-compatible"])
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .spawn()?;
        Ok(Self { child, input })
    }

    pub fn submit(&mut self, buttons: u32, axes: [i16; 4], triggers: [u16; 2]) -> io::Result<()> {
        if self.child.try_wait()?.is_some() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        self.input
            .write_all(frame(buttons, axes, triggers).as_bytes())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // Closing stdin ends the feed; don't let a hung child outlive a lease.
        let _ = self.input.shutdown(std::net::Shutdown::Write);
        // Allow the CLI to unpublish cleanly on EOF within the 100 ms worker budget.
        let deadline = std::time::Instant::now() + Duration::from_millis(30);
        while std::time::Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ojd_frames_are_full_state_with_analog_triggers_and_separate_hat() {
        let line = frame(0x1ffff, [-32767, 0, 32767, 0], [0, 32767]);
        assert_eq!(
            line.trim_end(),
            r#"{"buttons":["South","East","West","North","LeftShoulder","RightShoulder","Back","Start","LeftStickClick","RightStickClick","Guide"],"dpad":["DpadUp","DpadDown","DpadLeft","DpadRight"],"axes":{"LeftStickX":-1,"LeftStickY":0,"RightStickX":1,"RightStickY":0,"LeftTrigger":0,"RightTrigger":1}}"#
        );
        assert!(line.ends_with('\n'));
        assert!(frame(0, [0; 4], [0; 2]).starts_with("{\"buttons\":[],\"dpad\":[]"));
    }
}
