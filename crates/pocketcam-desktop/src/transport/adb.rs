use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use tokio::sync::{mpsc, watch};

pub const ADB_LOCAL_PORT: u16 = 19_876;
pub const ANDROID_ABSTRACT_SOCKET: &str = "pocketcam_sock";
const ADB_POLL_INTERVAL: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdbEvent {
    Forwarded { serial: String, port: u16 },
    NoDevice,
    AdbMissing,
}

/// Parses `adb devices` stdout and returns serial numbers of authorized (`device`) targets.
pub fn parse_adb_devices(stdout: &str) -> Vec<String> {
    let mut serials = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("List of devices") || trimmed.starts_with('*')
        {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        if let (Some(serial), Some(state)) = (parts.next(), parts.next())
            && state == "device"
        {
            serials.push(serial.to_owned());
        }
    }
    serials
}

fn resolve_adb_candidates() -> Vec<PathBuf> {
    let mut list = vec![PathBuf::from("adb")];
    #[cfg(target_os = "windows")]
    {
        for var in ["LOCALAPPDATA", "ANDROID_HOME", "ANDROID_SDK_ROOT"] {
            if let Ok(base) = std::env::var(var) {
                let candidate = if var == "LOCALAPPDATA" {
                    PathBuf::from(base).join("Android\\Sdk\\platform-tools\\adb.exe")
                } else {
                    PathBuf::from(base).join("platform-tools\\adb.exe")
                };
                if candidate.is_file() {
                    list.push(candidate);
                }
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
            if let Ok(base) = std::env::var(var) {
                let candidate = PathBuf::from(base).join("platform-tools/adb");
                if candidate.is_file() {
                    list.push(candidate);
                }
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let candidate = PathBuf::from(home).join("Android/Sdk/platform-tools/adb");
            if candidate.is_file() {
                list.push(candidate);
            }
        }
    }
    list
}

fn hidden_command(program: &std::path::Path) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn probe_and_forward() -> AdbEvent {
    let mut adb_bin: Option<PathBuf> = None;
    let mut devices_stdout = None;

    for candidate in resolve_adb_candidates() {
        match hidden_command(&candidate).arg("devices").output() {
            Ok(out) => {
                adb_bin = Some(candidate);
                if out.status.success() {
                    devices_stdout = Some(String::from_utf8_lossy(&out.stdout).into_owned());
                }
                break;
            }
            Err(_) => continue,
        }
    }

    let Some(adb) = adb_bin else {
        return AdbEvent::AdbMissing;
    };
    let Some(stdout) = devices_stdout else {
        return AdbEvent::NoDevice;
    };

    let serials = parse_adb_devices(&stdout);
    let Some(serial) = serials.into_iter().next() else {
        return AdbEvent::NoDevice;
    };

    let tcp_spec = format!("tcp:{ADB_LOCAL_PORT}");
    let sock_spec = format!("localabstract:{ANDROID_ABSTRACT_SOCKET}");
    let fwd = hidden_command(&adb)
        .args(["-s", &serial, "forward", &tcp_spec, &sock_spec])
        .output();

    match fwd {
        Ok(res) if res.status.success() => AdbEvent::Forwarded {
            serial,
            port: ADB_LOCAL_PORT,
        },
        _ => AdbEvent::NoDevice,
    }
}

/// Polls `adb devices` every 1.5 s and forwards `tcp:19876 -> localabstract:pocketcam_sock`
/// whenever an authorized Android device is connected over USB.
pub fn spawn_adb_watcher(
    tx: mpsc::UnboundedSender<AdbEvent>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(ADB_POLL_INTERVAL);
        let mut last_event: Option<AdbEvent> = None;

        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    let event = tokio::task::spawn_blocking(probe_and_forward)
                        .await
                        .unwrap_or(AdbEvent::NoDevice);

                    if last_event.as_ref() != Some(&event) || matches!(event, AdbEvent::Forwarded { .. }) {
                        let _ = tx.send(event.clone());
                        last_event = Some(event);
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_adb_devices_extracts_authorized_serials_only() {
        let sample = "\
List of devices attached
* daemon not running; starting now at tcp:5037
* daemon started successfully
R58N123456A\tdevice
emulator-5554\toffline
9999AABB\tunauthorized
XYZ12345\tdevice
";
        assert_eq!(parse_adb_devices(sample), vec!["R58N123456A", "XYZ12345"]);
        assert!(parse_adb_devices("List of devices attached\n\n").is_empty());
    }
}
