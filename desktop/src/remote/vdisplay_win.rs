//! The virtual display on Windows (see docs/proposals/remotesync/
//! remote-desktop.md, "Virtual Display (Windows)"): the VirtualDrivers
//! project's Virtual Display Driver, installed disabled with the service,
//! and enabled with one monitor only while a session needs a display on a
//! computer that has none turned on.
//!
//! The driver's command pipe isn't used (any user may write to it, and its
//! reload doesn't work): the settings file is written, and the device is
//! enabled and disabled.

use std::ffi::c_void;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_DEVNODE_STATUS_FLAGS, CM_Get_DevNode_Status, CM_PROB, CR_SUCCESS, DI_FUNCTION,
    DICD_GENERATE_ID, DICS_DISABLE, DICS_ENABLE, DICS_FLAG_GLOBAL, DIF_PROPERTYCHANGE,
    DIF_REGISTERDEVICE, DIF_REMOVE, DN_STARTED, HDEVINFO, INSTALLFLAG_FORCE,
    SETUP_DI_GET_CLASS_DEVS_FLAGS, SP_CLASSINSTALL_HEADER, SP_DEVINFO_DATA, SP_PROPCHANGE_PARAMS,
    SPDRP_HARDWAREID, SetupDiCallClassInstaller, SetupDiCreateDeviceInfoList,
    SetupDiCreateDeviceInfoW, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
    SetupDiGetClassDevsW, SetupDiGetDeviceRegistryPropertyW, SetupDiSetClassInstallParamsW,
    SetupDiSetDeviceRegistryPropertyW, UpdateDriverForPlugAndPlayDevicesW,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::Cryptography::{
    CERT_CONTEXT, CERT_OPEN_STORE_FLAGS, CERT_QUERY_CONTENT_CTL, CERT_QUERY_CONTENT_FLAG_ALL,
    CERT_QUERY_CONTENT_TYPE, CERT_QUERY_FORMAT_FLAG_ALL, CERT_QUERY_OBJECT_FILE,
    CERT_STORE_ADD_REPLACE_EXISTING, CERT_STORE_PROV_SYSTEM_W, CERT_SYSTEM_STORE_LOCAL_MACHINE,
    CTL_CONTEXT, CertAddCertificateContextToStore, CertCloseStore, CertFreeCTLContext,
    CertFreeCertificateContext, CertOpenStore, CryptMsgClose, CryptMsgGetAndVerifySigner,
    CryptQueryObject, HCERTSTORE,
};
use windows::Win32::Security::{
    DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    SetFileSecurityW,
};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, REG_DWORD, REG_SZ, RRF_RT_REG_DWORD, RegDeleteKeyValueW, RegGetValueW,
    RegSetKeyValueW,
};
use windows::core::{BOOL, GUID, HSTRING, PCWSTR};

/// The driver's device, created by the installation (the INF matches it).
const HARDWARE_ID: &str = r"Root\MttVDD";
/// Display adapters.
const DISPLAY_CLASS: GUID = GUID::from_u128(0x4d36e968_e325_11ce_bfc1_08002be10318);
/// Where the driver reads `VDDPATH`, its settings' folder.
const DRIVER_KEY: &str = r"SOFTWARE\MikeTheTech\VirtualDisplayDriver";
/// RemoteSync's mark that the device is its own (absent: another program's,
/// left alone).
const OURS_KEY: &str = r"SOFTWARE\RemoteSync";
const OURS_VALUE: &str = "VirtualDisplay";

/// The driver's settings, in a folder only SYSTEM and administrators
/// change.
pub fn settings_dir() -> PathBuf {
    let data = std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into());
    PathBuf::from(data).join("RemoteSync").join("display")
}

/// `remotesync virtual-display install <folder>` (by the installation for
/// everyone, as an administrator): the driver from `folder` (its INF, DLL
/// and catalog), its publisher trusted, the device created and disabled.
pub fn install(folder: &Path) -> Result<String> {
    if find_device()?.is_some() && !ours() {
        return Ok(
            "the virtual display driver of another program is installed and was left unchanged"
                .into(),
        );
    }
    let step = |what: &str| eprintln!("virtual display: {what}");
    step("trusting the driver's publisher");
    // Not trusted, Windows asks whoever installs to confirm the publisher
    // instead: worth going on.
    if let Err(e) = trust_publisher(&folder.join("MttVDD.cat")) {
        step(&format!(
            "its publisher is not trusted ({e:#}): Windows asks instead"
        ));
    }
    step("writing its settings");
    write_settings(1920, 1080)?;
    set_string(DRIVER_KEY, "VDDPATH", &settings_dir().display().to_string())?;
    set_dword(OURS_KEY, OURS_VALUE, 1)?;
    if find_device()?.is_none() {
        step("creating its device");
        create_device().context("creating the virtual display's device")?;
    }
    step("installing the driver");
    let restart = update_driver(&folder.join("MttVDD.inf"))
        .context("installing the virtual display driver")?;
    step("disabling it until a session needs it");
    set_enabled(false)?;
    Ok(if restart {
        "installed (disabled until a session requires it); Windows requires a restart first".into()
    } else {
        "installed (disabled until a session requires it)".into()
    })
}

/// `remotesync virtual-display uninstall`: RemoteSync's device removed
/// (the driver package stays in Windows' store, unused).
pub fn uninstall() -> Result<String> {
    if !ours() {
        return Ok("RemoteSync's virtual display is not installed".into());
    }
    if let Some(dev) = find_device()? {
        dev.call(DIF_REMOVE)?;
    }
    delete_value(DRIVER_KEY, "VDDPATH");
    delete_value(OURS_KEY, OURS_VALUE);
    Ok("removed".into())
}

/// One monitor of `size` (enabled), or none (disabled).
pub fn set(size: Option<(u32, u32)>) -> Result<()> {
    if !ours() {
        bail!(
            "RemoteSync's virtual display is not installed (it comes with the installation for \
             everyone)"
        );
    }
    match size {
        Some((w, h)) => {
            write_settings(w, h)?;
            // Read at the device's start: off first if it's on.
            set_enabled(false)?;
            set_enabled(true)?;
            wait_started()
        }
        None => set_enabled(false),
    }
}

/// The driver's settings: the release's defaults, with one monitor of one
/// mode, and no logs sent to its pipe.
fn write_settings(width: u32, height: u32) -> Result<()> {
    let (width, height) = (width.clamp(640, 7680), height.clamp(480, 4320));
    let xml = SETTINGS
        .replace("{width}", &width.to_string())
        .replace("{height}", &height.to_string());
    let dir = settings_dir();
    std::fs::create_dir_all(&dir)?;
    open_to_readers(&dir).context("letting the driver read its settings")?;
    // Written anew, so the file takes the folder's permissions.
    let file = dir.join("vdd_settings.xml");
    let _ = std::fs::remove_file(&file);
    std::fs::write(&file, xml)?;
    Ok(())
}

/// The driver runs in Windows' driver host, as a service account: it
/// reads its settings, which nobody but SYSTEM and administrators changes.
/// (ProgramData\RemoteSync itself is for SYSTEM and administrators only.)
fn open_to_readers(dir: &Path) -> Result<()> {
    let sddl = HSTRING::from("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FR;;;WD)");
    let path = HSTRING::from(dir.as_os_str());
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: a descriptor made from the string, applied, then freed once.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &sddl,
            SDDL_REVISION_1,
            &mut sd,
            None,
        )?;
        let ok = SetFileSecurityW(
            &path,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            sd,
        );
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        ok.ok()?;
    }
    Ok(())
}

/// Waits for Windows to start the device (5 s at most): its problem in
/// words if it doesn't.
fn wait_started() -> Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let dev = find_device()?.context("the virtual display's device is missing")?;
        let mut status = CM_DEVNODE_STATUS_FLAGS(0);
        let mut problem = CM_PROB(0);
        // SAFETY: out-pointers to locals; the device's instance handle.
        let r = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, dev.data.DevInst, 0) };
        if r == CR_SUCCESS && status.0 & DN_STARTED.0 != 0 {
            return Ok(());
        }
        if std::time::Instant::now() > deadline {
            bail!(
                "Windows did not start the virtual display: {}",
                match problem.0 {
                    14 => "a restart is required first (problem 14)".to_string(),
                    10 => "its driver did not start (problem 10)".to_string(),
                    22 => "it is disabled (problem 22)".to_string(),
                    28 => "its driver is not installed (problem 28)".to_string(),
                    52 => "Windows rejected the driver's signature (problem 52)".to_string(),
                    0 => "no reason was given".to_string(),
                    n => format!("problem {n}"),
                }
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

const SETTINGS: &str = r#"<?xml version='1.0' encoding='utf-8'?>
<!-- Written by RemoteSync for its virtual display: one monitor, one mode. -->
<vdd_settings>
    <monitors>
        <count>1</count>
    </monitors>
    <gpu>
        <friendlyname>default</friendlyname>
    </gpu>
    <global>
        <g_refresh_rate>60</g_refresh_rate>
    </global>
    <resolutions>
        <resolution>
            <width>{width}</width>
            <height>{height}</height>
            <refresh_rate>60</refresh_rate>
        </resolution>
    </resolutions>
    <logging>
        <SendLogsThroughPipe>false</SendLogsThroughPipe>
        <logging>false</logging>
        <debuglogging>false</debuglogging>
    </logging>
    <colour>
        <SDR10bit>false</SDR10bit>
        <HDRPlus>false</HDRPlus>
        <ColourFormat>RGB</ColourFormat>
    </colour>
    <cursor>
        <HardwareCursor>true</HardwareCursor>
        <CursorMaxX>128</CursorMaxX>
        <CursorMaxY>128</CursorMaxY>
        <AlphaCursorSupport>true</AlphaCursorSupport>
        <XorCursorSupportLevel>2</XorCursorSupportLevel>
    </cursor>
    <edid>
        <CustomEdid>false</CustomEdid>
        <CustomDisplayId>false</CustomDisplayId>
        <PreventSpoof>false</PreventSpoof>
        <EdidCeaOverride>false</EdidCeaOverride>
    </edid>
    <iddcx>
        <D3D12SwapChain>true</D3D12SwapChain>
        <VirtualI2c>false</VirtualI2c>
        <StaticDesktopReencodeFrameCount>0</StaticDesktopReencodeFrameCount>
    </iddcx>
    <edid_integration>
        <enabled>false</enabled>
        <auto_configure_from_edid>false</auto_configure_from_edid>
        <edid_profile_path>EDID/monitor_profile.xml</edid_profile_path>
        <override_manual_settings>false</override_manual_settings>
        <fallback_on_error>true</fallback_on_error>
    </edid_integration>
    <auto_resolutions>
        <enabled>false</enabled>
        <source_priority>manual</source_priority>
        <preferred_mode>
            <use_edid_preferred>false</use_edid_preferred>
            <fallback_width>{width}</fallback_width>
            <fallback_height>{height}</fallback_height>
            <fallback_refresh>60</fallback_refresh>
        </preferred_mode>
    </auto_resolutions>
</vdd_settings>
"#;

/// Whether the device is RemoteSync's (its installation marked it).
fn ours() -> bool {
    let key = HSTRING::from(OURS_KEY);
    let name = HSTRING::from(OURS_VALUE);
    let mut value = 0u32;
    let mut size = 4u32;
    // SAFETY: reads a DWORD into a local of that size.
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &key,
            &name,
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::from_mut(&mut value).cast()),
            Some(&mut size),
        )
    };
    r == ERROR_SUCCESS && value == 1
}

fn set_string(key: &str, name: &str, value: &str) -> Result<()> {
    let (key, name) = (HSTRING::from(key), HSTRING::from(name));
    let data: Vec<u16> = value.encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated UTF-16 string of the given byte length.
    let r = unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            &key,
            &name,
            REG_SZ.0,
            Some(data.as_ptr().cast()),
            u32::try_from(data.len() * 2)?,
        )
    };
    if r != ERROR_SUCCESS {
        bail!("setting HKLM\\{key}\\{name}: {r:?}");
    }
    Ok(())
}

fn set_dword(key: &str, name: &str, value: u32) -> Result<()> {
    let (key, name) = (HSTRING::from(key), HSTRING::from(name));
    // SAFETY: a DWORD of 4 bytes.
    let r = unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            &key,
            &name,
            REG_DWORD.0,
            Some(std::ptr::from_ref(&value).cast()),
            4,
        )
    };
    if r != ERROR_SUCCESS {
        bail!("setting HKLM\\{key}\\{name}: {r:?}");
    }
    Ok(())
}

fn delete_value(key: &str, name: &str) {
    let (key, name) = (HSTRING::from(key), HSTRING::from(name));
    // SAFETY: deletes a value by name; a missing one is fine.
    let _ = unsafe { RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, &key, &name) };
}

/// A device in a SetupAPI list (the list destroyed when dropped).
struct Device {
    set: HDEVINFO,
    data: SP_DEVINFO_DATA,
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: the list this device was found or made in, destroyed once.
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.set) };
    }
}

impl Device {
    fn call(&self, function: DI_FUNCTION) -> Result<()> {
        // SAFETY: the device's own list and data.
        unsafe { SetupDiCallClassInstaller(function, self.set, Some(&self.data)) }?;
        Ok(())
    }
}

/// The driver's device, if there is one (enabled or not).
fn find_device() -> Result<Option<Device>> {
    // SAFETY: SetupAPI enumeration; each device's hardware IDs are read
    // into a buffer of the size given.
    unsafe {
        let set = SetupDiGetClassDevsW(
            Some(&DISPLAY_CLASS),
            PCWSTR::null(),
            None,
            SETUP_DI_GET_CLASS_DEVS_FLAGS(0),
        )?;
        for i in 0.. {
            let mut data = SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInfo(set, i, &mut data).is_err() {
                break;
            }
            let mut buf = [0u8; 1024];
            if SetupDiGetDeviceRegistryPropertyW(
                set,
                &data,
                SPDRP_HARDWAREID,
                None,
                Some(&mut buf),
                None,
            )
            .is_err()
            {
                continue;
            }
            let ids: Vec<u16> = buf
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&pair| u16::from_le_bytes(pair))
                .collect();
            let ids = String::from_utf16_lossy(&ids);
            if ids
                .split('\0')
                .any(|id| id.eq_ignore_ascii_case(HARDWARE_ID))
            {
                return Ok(Some(Device { set, data }));
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
        Ok(None)
    }
}

/// A new root-enumerated device with the driver's hardware ID (as `devcon
/// install` makes one).
fn create_device() -> Result<()> {
    // SAFETY: a new list with one device, registered; the hardware ID is a
    // NUL-terminated multi-string of the byte length given.
    unsafe {
        let set = SetupDiCreateDeviceInfoList(Some(&DISPLAY_CLASS), None)?;
        let mut device = Device {
            set,
            data: SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            },
        };
        SetupDiCreateDeviceInfoW(
            device.set,
            &HSTRING::from("Display"),
            &DISPLAY_CLASS,
            PCWSTR::null(),
            None,
            DICD_GENERATE_ID,
            Some(&mut device.data),
        )?;
        let ids: Vec<u8> = HARDWARE_ID
            .encode_utf16()
            .chain([0, 0])
            .flat_map(u16::to_le_bytes)
            .collect();
        SetupDiSetDeviceRegistryPropertyW(
            device.set,
            &mut device.data,
            SPDRP_HARDWAREID,
            Some(&ids),
        )?;
        device.call(DIF_REGISTERDEVICE)?;
    }
    Ok(())
}

/// Installs the driver from `inf` on the device: whether Windows wants a
/// restart for it.
fn update_driver(inf: &Path) -> Result<bool> {
    let inf = HSTRING::from(inf.as_os_str());
    let mut restart = BOOL(0);
    // SAFETY: both strings and the flag outlive the call.
    unsafe {
        UpdateDriverForPlugAndPlayDevicesW(
            None,
            &HSTRING::from(HARDWARE_ID),
            &inf,
            INSTALLFLAG_FORCE,
            Some(&mut restart),
        )
    }?;
    Ok(restart.as_bool())
}

/// Enables or disables the device.
fn set_enabled(on: bool) -> Result<()> {
    let dev = find_device()?.context("the virtual display's device is missing")?;
    let params = SP_PROPCHANGE_PARAMS {
        ClassInstallHeader: SP_CLASSINSTALL_HEADER {
            cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
            InstallFunction: DIF_PROPERTYCHANGE,
        },
        StateChange: if on { DICS_ENABLE } else { DICS_DISABLE },
        Scope: DICS_FLAG_GLOBAL,
        HwProfile: 0,
    };
    // SAFETY: the parameters' header heads a structure of the size given.
    unsafe {
        SetupDiSetClassInstallParamsW(
            dev.set,
            Some(&dev.data),
            Some(&params.ClassInstallHeader),
            size_of::<SP_PROPCHANGE_PARAMS>() as u32,
        )?;
    }
    dev.call(DIF_PROPERTYCHANGE).with_context(|| {
        format!(
            "{} the virtual display",
            if on { "enabling" } else { "disabling" }
        )
    })
}

/// Adds the certificate that signed `catalog` to the computer's Trusted
/// Publishers, so Windows installs the driver without asking.
fn trust_publisher(catalog: &Path) -> Result<()> {
    let path = HSTRING::from(catalog.as_os_str());
    let mut kind = CERT_QUERY_CONTENT_TYPE(0);
    let mut store = HCERTSTORE::default();
    let mut msg: *mut c_void = std::ptr::null_mut();
    let mut context: *mut c_void = std::ptr::null_mut();
    // SAFETY: the catalog's certificates, message and context, each checked
    // for null before use and released once below; the signer's
    // certificate info is read into a buffer of the size asked.
    unsafe {
        CryptQueryObject(
            CERT_QUERY_OBJECT_FILE,
            path.as_ptr().cast(),
            CERT_QUERY_CONTENT_FLAG_ALL,
            CERT_QUERY_FORMAT_FLAG_ALL,
            0,
            None,
            Some(&mut kind),
            None,
            Some(&mut store),
            Some(&mut msg),
            Some(&mut context),
        )?;
        // A catalog is a certificate trust list: its signed message and
        // certificates come with its context (the message pointer may stay
        // empty).
        let ctl: *const CTL_CONTEXT = if kind == CERT_QUERY_CONTENT_CTL {
            context.cast_const().cast()
        } else {
            std::ptr::null()
        };
        let (signed, certs) = match (msg.is_null(), ctl.as_ref()) {
            (false, _) => (msg.cast_const(), store),
            (true, Some(c)) => (c.hCryptMsg.cast_const(), c.hCertStore),
            (true, None) => (std::ptr::null(), store),
        };
        let done = (|| -> Result<()> {
            if signed.is_null() {
                bail!("the catalog is not signed (content type {})", kind.0);
            }
            // The signer, found among the catalog's certificates however
            // the signature names it (issuer and serial, or key ID), and
            // its signature checked.
            let mut signer: *mut CERT_CONTEXT = std::ptr::null_mut();
            let stores = [certs];
            let stores = (!certs.is_invalid()).then_some(&stores[..]);
            CryptMsgGetAndVerifySigner(signed, stores, 0, Some(&mut signer), None)
                .context("the catalog's signature")?;
            if signer.is_null() {
                bail!("the catalog has no signer");
            }
            let name = HSTRING::from("TrustedPublisher");
            let trusted = CertOpenStore(
                CERT_STORE_PROV_SYSTEM_W,
                Default::default(),
                None,
                CERT_OPEN_STORE_FLAGS(CERT_SYSTEM_STORE_LOCAL_MACHINE),
                Some(name.as_ptr().cast()),
            );
            let added = trusted.and_then(|t| {
                let r = CertAddCertificateContextToStore(
                    Some(t),
                    signer,
                    CERT_STORE_ADD_REPLACE_EXISTING,
                    None,
                );
                let _ = CertCloseStore(Some(t), 0);
                r
            });
            let _ = CertFreeCertificateContext(Some(signer));
            added?;
            Ok(())
        })();
        if !msg.is_null() {
            let _ = CryptMsgClose(Some(msg));
        }
        if !store.is_invalid() {
            let _ = CertCloseStore(Some(store), 0);
        }
        if !ctl.is_null() {
            let _ = CertFreeCTLContext(Some(ctl));
        }
        done
    }
}
