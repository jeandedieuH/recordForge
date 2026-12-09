use std::ffi::OsStr;
use std::process::Command;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// Windows creation flag `CREATE_NO_WINDOW` (0x08000000).
///
/// Prevents Windows from allocating/displaying a new console window (conhost / Windows Terminal)
/// when a console executable (such as FFmpeg or FFprobe) is spawned from a GUI application.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x08000000;

/// Windows process priority class `ABOVE_NORMAL_PRIORITY_CLASS` (0x00008000).
///
/// Keeps live capture FFmpeg processes ahead of background tasks and prevents
/// Windows 11 EcoQoS from starving minimized capture pipelines.
#[cfg(windows)]
pub const ABOVE_NORMAL_PRIORITY_CLASS: u32 = 0x0000_8000;

/// Create a `std::process::Command` configured with `CREATE_NO_WINDOW` on Windows
/// to ensure background tasks (like FFmpeg/FFprobe) run silently without flashing
/// console windows over the GUI in production desktop builds.
pub fn create_command<S: AsRef<OsStr>>(program: S) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Create a `std::process::Command` for live capture processes, running hidden
/// and at `ABOVE_NORMAL_PRIORITY_CLASS` on Windows.
pub fn create_capture_command<S: AsRef<OsStr>>(program: S) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW | ABOVE_NORMAL_PRIORITY_CLASS);
    }
    cmd
}

#[cfg(windows)]
fn disable_eco_qos_handle(handle: windows::Win32::Foundation::HANDLE) {
    use std::ffi::c_void;
    use std::mem::size_of;
    use windows::Win32::System::Threading::{
        ProcessPowerThrottling, SetProcessInformation, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    };

    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    // Best-effort opt-out of Windows 11 EcoQoS / Efficiency Mode throttling.
    unsafe {
        let _ = SetProcessInformation(
            handle,
            ProcessPowerThrottling,
            (&state as *const PROCESS_POWER_THROTTLING_STATE).cast::<c_void>(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

/// Opt an external capture child process out of Windows 11 EcoQoS throttling.
/// Best-effort no-op on failure or non-Windows platforms.
#[cfg(windows)]
pub fn disable_process_eco_qos(pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_SET_INFORMATION};

    if pid == 0 {
        return;
    }
    if let Ok(handle) = unsafe { OpenProcess(PROCESS_SET_INFORMATION, false, pid) } {
        disable_eco_qos_handle(handle);
        unsafe {
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(not(windows))]
pub fn disable_process_eco_qos(_pid: u32) {}

/// Opt the current process out of Windows 11 EcoQoS throttling while recording.
#[cfg(windows)]
pub fn disable_current_process_eco_qos() {
    use windows::Win32::System::Threading::GetCurrentProcess;

    let handle = unsafe { GetCurrentProcess() };
    disable_eco_qos_handle(handle);
}

#[cfg(not(windows))]
pub fn disable_current_process_eco_qos() {}

/// RAII guard held during active recording to prevent Windows power throttling
/// (EcoQoS) and system/display sleep while a capture is live.
#[derive(Debug)]
pub struct CaptureExecutionGuard {
    _private: (),
}

impl CaptureExecutionGuard {
    pub fn acquire() -> Self {
        #[cfg(windows)]
        {
            use windows::Win32::System::Power::{
                SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
            };

            disable_current_process_eco_qos();
            unsafe {
                let _ = SetThreadExecutionState(
                    ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED,
                );
            }
        }
        Self { _private: () }
    }
}

impl Drop for CaptureExecutionGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS};

            unsafe {
                let _ = SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
    }
}

/// Extension trait to easily apply `CREATE_NO_WINDOW` on existing `Command` instances.
pub trait CommandExtNoWindow {
    fn no_window(&mut self) -> &mut Self;
}

impl CommandExtNoWindow for Command {
    fn no_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            self.creation_flags(CREATE_NO_WINDOW);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_configured_command() {
        let cmd = create_command("ffmpeg");
        assert_eq!(cmd.get_program(), "ffmpeg");

        let capture_cmd = create_capture_command("ffmpeg");
        assert_eq!(capture_cmd.get_program(), "ffmpeg");
    }

    #[test]
    fn capture_execution_guard_acquires_and_drops_cleanly() {
        let guard = CaptureExecutionGuard::acquire();
        drop(guard);
    }
}
