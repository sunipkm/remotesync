//! Finder's Quick Action, and switching it on.

use super::*;
use anyhow::Context;

fn workflow_dir() -> Result<PathBuf> {
    Ok(dirs::home_dir()
        .context("no home directory")?
        .join("Library/Services")
        .join(format!("{MENU_LABEL}.workflow")))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn install(exe: &Path) -> Result<String> {
    write_workflow(&workflow_dir()?, exe)?;
    switch_on();
    // Ask the services registry to pick it up now rather than at next login.
    let _ = std::process::Command::new("/System/Library/CoreServices/pbs")
        .arg("-update")
        .status();
    Ok("Added to Finder's Quick Actions".into())
}

/// Where macOS keeps whether a service shows, and where: a workflow
/// without an entry there isn't in Finder's right-click menu.
fn status_key() -> String {
    format!("(null) - {MENU_LABEL} - runWorkflowAsService")
}

/// Shows it in Finder's right-click menu and Quick Actions, and the
/// Services menu.
fn switch_on() {
    let modes = "<dict><key>presentation_modes</key><dict>\
        <key>ContextMenu</key><true/><key>FinderPreview</key><true/>\
        <key>ServicesMenu</key><true/><key>TouchBar</key><false/></dict></dict>";
    let r = std::process::Command::new("defaults")
        .args(["write", "pbs", "NSServicesStatus", "-dict-add"])
        // Quoted: the key's parentheses are property-list syntax.
        .arg(format!("\"{}\"", status_key()))
        .arg(modes)
        .status();
    if !r.is_ok_and(|s| s.success()) {
        log::info!("could not switch the Finder Quick Action on");
    }
}

pub fn switch_on_if_unset() {
    if !is_installed() {
        return;
    }
    let set = std::process::Command::new("defaults")
        .args(["read", "pbs", "NSServicesStatus"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&status_key()));
    if !set {
        switch_on();
        let _ = std::process::Command::new("/System/Library/CoreServices/pbs")
            .arg("-update")
            .status();
        log::info!("switched the Finder Quick Action on");
    }
}

pub(super) fn write_workflow(dir: &Path, exe: &Path) -> Result<()> {
    let contents = dir.join("Contents");
    std::fs::create_dir_all(&contents)?;
    std::fs::write(
        contents.join("Info.plist"),
        INFO_PLIST.replace("{LABEL}", MENU_LABEL),
    )?;
    // Detach: the Quick Action runner waits for the script, and the app
    // may become the long-running GUI instance.
    let command = format!(
        "nohup {} send \"$@\" >/dev/null 2>&1 &",
        sh_quote(&exe.to_string_lossy())
    );
    std::fs::write(
        contents.join("document.wflow"),
        WORKFLOW.replace("{COMMAND}", &xml_escape(&command)),
    )?;
    Ok(())
}

pub fn uninstall() -> Result<String> {
    let dir = workflow_dir()?;
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    let _ = std::process::Command::new("/System/Library/CoreServices/pbs")
        .arg("-update")
        .status();
    Ok("Removed".into())
}

pub fn is_installed() -> bool {
    workflow_dir().is_ok_and(|d| d.exists())
}

const INFO_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>NSServices</key>
	<array>
		<dict>
			<key>NSBackgroundColorName</key>
			<string>background</string>
			<key>NSIconName</key>
			<string>NSActionTemplate</string>
			<key>NSMenuItem</key>
			<dict>
				<key>default</key>
				<string>{LABEL}</string>
			</dict>
			<key>NSMessage</key>
			<string>runWorkflowAsService</string>
			<key>NSRequiredContext</key>
			<dict>
				<key>NSApplicationIdentifier</key>
				<string>com.apple.finder</string>
			</dict>
			<key>NSSendFileTypes</key>
			<array>
				<string>public.item</string>
			</array>
		</dict>
	</array>
</dict>
</plist>
"#;

const WORKFLOW: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>AMApplicationBuild</key>
	<string>523</string>
	<key>AMApplicationVersion</key>
	<string>2.10</string>
	<key>AMDocumentVersion</key>
	<string>2</string>
	<key>actions</key>
	<array>
		<dict>
			<key>action</key>
			<dict>
				<key>AMAccepts</key>
				<dict>
					<key>Container</key>
					<string>List</string>
					<key>Optional</key>
					<true/>
					<key>Types</key>
					<array>
						<string>com.apple.cocoa.string</string>
					</array>
				</dict>
				<key>AMActionVersion</key>
				<string>2.0.3</string>
				<key>AMApplication</key>
				<array>
					<string>Automator</string>
				</array>
				<key>AMParameterProperties</key>
				<dict>
					<key>COMMAND_STRING</key>
					<dict/>
					<key>CheckedForUserDefaultShell</key>
					<dict/>
					<key>inputMethod</key>
					<dict/>
					<key>shell</key>
					<dict/>
					<key>source</key>
					<dict/>
				</dict>
				<key>AMProvides</key>
				<dict>
					<key>Container</key>
					<string>List</string>
					<key>Types</key>
					<array>
						<string>com.apple.cocoa.string</string>
					</array>
				</dict>
				<key>ActionBundlePath</key>
				<string>/System/Library/Automator/Run Shell Script.action</string>
				<key>ActionName</key>
				<string>Run Shell Script</string>
				<key>ActionParameters</key>
				<dict>
					<key>COMMAND_STRING</key>
					<string>{COMMAND}</string>
					<key>CheckedForUserDefaultShell</key>
					<true/>
					<key>inputMethod</key>
					<integer>1</integer>
					<key>shell</key>
					<string>/bin/bash</string>
					<key>source</key>
					<string></string>
				</dict>
				<key>BundleIdentifier</key>
				<string>com.apple.RunShellScript</string>
				<key>CFBundleVersion</key>
				<string>2.0.3</string>
				<key>CanShowSelectedItemsWhenRun</key>
				<false/>
				<key>CanShowWhenRun</key>
				<true/>
				<key>Category</key>
				<array>
					<string>AMCategoryUtilities</string>
				</array>
				<key>Class Name</key>
				<string>RunShellScriptAction</string>
				<key>InputUUID</key>
				<string>8A2B3C4D-1E2F-4A5B-9C8D-7E6F5A4B3C2D</string>
				<key>Keywords</key>
				<array>
					<string>Shell</string>
					<string>Script</string>
				</array>
				<key>OutputUUID</key>
				<string>1D2C3B4A-5F6E-4D7C-8B9A-0F1E2D3C4B5A</string>
				<key>UUID</key>
				<string>5E4D3C2B-1A0F-4E9D-8C7B-6A5F4E3D2C1B</string>
				<key>UnlocalizedApplications</key>
				<array>
					<string>Automator</string>
				</array>
				<key>isViewVisible</key>
				<integer>1</integer>
				<key>location</key>
				<string>309.000000:253.000000</string>
				<key>nibPath</key>
				<string>/System/Library/Automator/Run Shell Script.action/Contents/Resources/Base.lproj/main.nib</string>
			</dict>
			<key>isViewVisible</key>
			<integer>1</integer>
		</dict>
	</array>
	<key>connectors</key>
	<dict/>
	<key>workflowMetaData</key>
	<dict>
		<key>applicationBundleIDsByPath</key>
		<dict/>
		<key>applicationPaths</key>
		<array/>
		<key>inputTypeIdentifier</key>
		<string>com.apple.Automator.fileSystemObject</string>
		<key>outputTypeIdentifier</key>
		<string>com.apple.Automator.nothing</string>
		<key>presentationMode</key>
		<integer>15</integer>
		<key>processesInput</key>
		<false/>
		<key>serviceApplicationBundleID</key>
		<string>com.apple.finder</string>
		<key>serviceApplicationPath</key>
		<string>/System/Library/CoreServices/Finder.app</string>
		<key>serviceInputTypeIdentifier</key>
		<string>com.apple.Automator.fileSystemObject</string>
		<key>serviceOutputTypeIdentifier</key>
		<string>com.apple.Automator.nothing</string>
		<key>serviceProcessesInput</key>
		<false/>
		<key>systemImageName</key>
		<string>NSActionTemplate</string>
		<key>useAutomaticInputType</key>
		<false/>
		<key>workflowTypeIdentifier</key>
		<string>com.apple.Automator.servicesMenu</string>
	</dict>
</dict>
</plist>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// The Quick Action must be valid plists, and Automator must actually
    /// run it, handing the selected paths to `remotesync send`.
    #[test]
    fn quick_action_runs_and_passes_paths() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("args.txt");
        // A stand-in "remotesync" that records its arguments.
        let fake = dir.path().join("fake remotesync");
        std::fs::write(
            &fake,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", out.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let wf = dir.path().join("Test.workflow");
        write_workflow(&wf, &fake).unwrap();
        for f in ["Info.plist", "document.wflow"] {
            let st = std::process::Command::new("plutil")
                .arg("-lint")
                .arg(wf.join("Contents").join(f))
                .status()
                .unwrap();
            assert!(st.success(), "{f} is not a valid plist");
        }
        let sel = dir.path().join("some file.txt");
        std::fs::write(&sel, b"x").unwrap();
        let st = std::process::Command::new("automator")
            .arg("-i")
            .arg(&sel)
            .arg(&wf)
            .status()
            .unwrap();
        assert!(st.success());
        // The script backgrounds the command; give it a moment.
        for _ in 0..50 {
            if out.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let args = std::fs::read_to_string(&out).unwrap();
        assert_eq!(args, format!("send\n{}\n", sel.display()));
    }
}
