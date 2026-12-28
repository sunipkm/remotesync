//! Scheduled tasks that run as SYSTEM: a host device's updates (see
//! `update/windows.rs`). For an administrator's process.

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use super::host::system_program;
use super::make_data_subdir;

/// The daily check for an update.
pub const DAILY: &str = "RemoteSync Host Update";
/// The installation of one, started once.
pub const INSTALLATION: &str = "RemoteSync Host Installation";
/// SYSTEM and administrators only.
const SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// The folder an update is kept in until it is installed.
pub fn update_dir() -> Result<std::path::PathBuf> {
    make_data_subdir("update", SDDL)
}

fn schtasks(args: &[&str]) -> Result<()> {
    let out = Command::new(system_program("schtasks.exe"))
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("schtasks")?;
    if !out.status.success() {
        bail!(
            "schtasks failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The task's definition. `nightly`: between 3 and 5 o'clock, or as soon as
/// the computer runs again; otherwise it runs only when started.
fn definition(program: &str, args: &str, nightly: bool) -> String {
    let triggers = if nightly {
        "<CalendarTrigger><StartBoundary>2026-01-01T03:00:00</StartBoundary>\
         <RandomDelay>PT2H</RandomDelay>\
         <ScheduleByDay><DaysInterval>1</DaysInterval></ScheduleByDay></CalendarTrigger>"
    } else {
        ""
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n\
         <Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\
         <Triggers>{triggers}</Triggers>\
         <Principals><Principal id=\"Author\"><UserId>S-1-5-18</UserId>\
         <RunLevel>HighestAvailable</RunLevel></Principal></Principals>\
         <Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\
         <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\
         <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\
         <StartWhenAvailable>true</StartWhenAvailable>\
         <ExecutionTimeLimit>PT8H</ExecutionTimeLimit></Settings>\
         <Actions Context=\"Author\"><Exec><Command>{}</Command>\
         <Arguments>{}</Arguments></Exec></Actions></Task>",
        escape(program),
        escape(args)
    )
}

/// Creates the task `name`, or replaces it.
pub fn create(name: &str, program: &Path, args: &str, nightly: bool) -> Result<()> {
    let program = program.to_str().context("the path is not Unicode")?;
    // schtasks reads UTF-16 with its byte order mark.
    let mut xml = vec![0xFF, 0xFE];
    for unit in definition(program, args, nightly).encode_utf16() {
        xml.extend_from_slice(&unit.to_le_bytes());
    }
    let file = update_dir()?.join("task.xml");
    std::fs::write(&file, xml).context("writing the task")?;
    let path = file.to_str().context("the path is not Unicode")?;
    let done = schtasks(&["/Create", "/TN", name, "/XML", path, "/F"]);
    let _ = std::fs::remove_file(&file);
    done
}

pub fn start(name: &str) -> Result<()> {
    schtasks(&["/Run", "/TN", name])
}

pub fn exists(name: &str) -> bool {
    schtasks(&["/Query", "/TN", name]).is_ok()
}

pub fn delete(name: &str) -> Result<()> {
    if exists(name) {
        schtasks(&["/Delete", "/TN", name, "/F"])?;
    }
    Ok(())
}

/// The uninstaller's: the tasks, and what an update left.
pub(super) fn forget() {
    for name in [DAILY, INSTALLATION] {
        if let Err(e) = delete(name) {
            log::warn!("{name}: {e:#}");
        }
    }
    let _ = std::fs::remove_dir_all(super::data_dir().join("update"));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs an administrator.
    #[test]
    fn tasks_come_and_go() {
        if !crate::signin::elevated() {
            return;
        }
        let name = format!("RemoteSync Test {}", std::process::id());
        let cmd = system_program("cmd.exe");
        for nightly in [true, false] {
            create(&name, &cmd, "/c exit 0 & rem <x>", nightly).unwrap();
            assert!(exists(&name));
        }
        start(&name).unwrap();
        delete(&name).unwrap();
        assert!(!exists(&name));
    }
}
