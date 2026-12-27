//! Installing and removing the service, with its firewall rule.

use std::time::Duration;

use anyhow::{Result, bail};
use windows_service::service::{
    ServiceAccess, ServiceErrorControl, ServiceInfo, ServiceStartType, ServiceState, ServiceType,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, OpenProcess, WaitForSingleObject};

use super::enrolling::give_back_all;
use super::folder::make_private_dir;
use super::security::Owned;
use super::{SERVICE, host, users_dir};

pub(super) fn manager() -> Result<ServiceManager> {
    Ok(ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )?)
}

pub(super) const ACCESS: ServiceAccess = ServiceAccess::QUERY_STATUS
    .union(ServiceAccess::START)
    .union(ServiceAccess::STOP)
    .union(ServiceAccess::CHANGE_CONFIG)
    .union(ServiceAccess::DELETE);

/// Waits up to `limit` for process `pid` to exit.
pub(super) fn wait_for_exit(pid: u32, limit: Duration) {
    use windows_sys::Win32::System::Threading::PROCESS_SYNCHRONIZE;
    let process = Owned(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) });
    if !process.0.is_null() {
        unsafe { WaitForSingleObject(process.0, limit.as_millis() as u32) };
    }
}

pub(super) fn stop(service: &windows_service::service::Service) {
    if service.stop().is_err() {
        return; // not running
    }
    for _ in 0..50 {
        if service
            .query_status()
            .is_ok_and(|s| s.current_state == ServiceState::Stopped)
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// As an administrator (the installer, for everyone on the computer): the
/// service installed, or updated to this program, and started; nodes of
/// enrolled users start again with it.
pub(super) fn install() -> Result<()> {
    make_private_dir(&users_dir())?;
    forget_tasks();
    // Earlier builds' service: its copy of the program, version and
    // records, beside this program (an earlier build, finding them, would
    // count its user enrolled and remove the service as they leave).
    if let Some(dir) = std::env::current_exe()?.parent() {
        let _ = std::fs::remove_file(dir.join("remotesync-service.exe"));
        let _ = std::fs::remove_file(dir.join("version"));
        let _ = std::fs::remove_dir_all(dir.join("users"));
    }
    if host::is() {
        host::create()?;
    }
    let manager = manager()?;
    let existing = manager.open_service(SERVICE, ACCESS).ok();
    if let Some(s) = &existing {
        stop(s);
    }
    let info = ServiceInfo {
        name: SERVICE.into(),
        display_name: "RemoteSync".into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: std::env::current_exe()?,
        launch_arguments: vec!["service".into(), "run".into()],
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    };
    let service = match existing {
        Some(s) => {
            s.change_config(&info)?;
            s
        }
        None => {
            let s = manager.create_service(&info, ACCESS)?;
            s.set_description(if host::is() {
                "Lets authorized devices view and control this computer through RemoteSync."
            } else {
                "Runs RemoteSync for users who keep it running when logged out, and gives \
                 it the keyboard and mouse of the user on the screen."
            })?;
            s
        }
    };
    service.start(&[] as &[&std::ffi::OsStr])?;
    // Windows asks about the firewall only for programs started on a
    // desktop: never for the nodes, which then get no connection they
    // didn't start (no direct paths, no LAN connections to them).
    if let Err(e) = firewall(true) {
        log::warn!("firewall: {e:#}");
    }
    log::info!("installed the service");
    Ok(())
}

/// As an administrator (the uninstaller): every key back to its user's
/// home, the service removed with its records.
pub(super) fn uninstall() -> Result<()> {
    let manager = manager()?;
    if let Ok(s) = manager.open_service(SERVICE, ACCESS) {
        stop(&s);
        s.delete()?;
    }
    if host::is() {
        host::remove();
    } else {
        give_back_all();
    }
    let _ = firewall(false);
    let _ = crate::signin::forget();
    let _ = std::fs::remove_dir_all(users_dir());
    log::info!("removed the service");
    Ok(())
}

/// The scheduled tasks earlier builds ran nodes from (`\RemoteSync\…`).
fn forget_tasks() {
    use std::os::windows::process::CommandExt;
    let Ok(out) = std::process::Command::new("schtasks.exe")
        .args(["/Query", "/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some(name) = line.split(',').next().map(|n| n.trim_matches('"')) else {
            continue;
        };
        if name.starts_with(r"\RemoteSync\") {
            let _ = std::process::Command::new("schtasks.exe")
                .args(["/Delete", "/TN", name, "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            log::info!("removed the task {name}");
        }
    }
}

/// The firewall rule letting connections in to the installed program (all
/// network profiles, as others such as Parsec do): put in place again, or
/// taken out.
fn firewall(allow: bool) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const RULE: &str = "name=RemoteSync (service)";
    let netsh = |args: &[&str]| {
        std::process::Command::new("netsh.exe")
            .args(["advfirewall", "firewall"])
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
    };
    let _ = netsh(&["delete", "rule", RULE]);
    if !allow {
        return Ok(());
    }
    let program = format!("program={}", std::env::current_exe()?.display());
    let out = netsh(&[
        "add",
        "rule",
        RULE,
        "dir=in",
        "action=allow",
        &program,
        "enable=yes",
        "profile=any",
    ])?;
    if !out.status.success() {
        bail!("netsh: {}", String::from_utf8_lossy(&out.stdout).trim());
    }
    Ok(())
}
