//! Tests of the settings that are read alone.

use super::*;

#[test]
fn the_calls_devices_are_kept_and_read_alone() {
    let dir = tempfile::tempdir().unwrap();
    let calls = Calls {
        speakers: Some(CallDevice {
            id: "{0.0.0}.{abc}".into(),
            name: "Headset \"Two\"".into(),
        }),
        ..Default::default()
    };
    let cfg = Config {
        calls: calls.clone(),
        ..Default::default()
    };
    std::fs::write(
        dir.path().join(CONFIG_FILE),
        toml::to_string_pretty(&cfg).unwrap(),
    )
    .unwrap();
    assert_eq!(Calls::read(dir.path()), Some(calls));
    std::fs::write(dir.path().join(CONFIG_FILE), "name = \"studio\"\n").unwrap();
    assert_eq!(Calls::read(dir.path()), Some(Calls::default()));
}

#[test]
fn remote_desktops_settings_are_read_alone() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(RemoteDesktop::read(dir.path()), RemoteDesktop::default());
    // Written before the bitrates were settings, among others.
    std::fs::write(
        dir.path().join(CONFIG_FILE),
        "name = \"studio\"\n[remote_desktop]\nallow = false\nvideo_kbps = 5000\n",
    )
    .unwrap();
    let r = RemoteDesktop::read(dir.path());
    assert_eq!((r.allow, r.lock_on_disconnect), (false, true));
    assert_eq!((r.video_kbps, r.audio_kbps, r.fps), (5000, 128, 30));
}
