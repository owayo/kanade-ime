use super::*;
use windows::{
    Win32::System::Registry::*,
    core::{PCWSTR, w},
};
const KEY: PCWSTR = w!("Software\\Classes\\CLSID\\{6DAFA84E-C56A-42BE-983E-0D18F3DC5B21}");
const SERVER: PCWSTR =
    w!("Software\\Classes\\CLSID\\{6DAFA84E-C56A-42BE-983E-0D18F3DC5B21}\\InprocServer32");
const CATEGORIES: [GUID; 7] = [
    GUID_TFCAT_TIP_KEYBOARD,
    GUID_TFCAT_DISPLAYATTRIBUTEPROVIDER,
    GUID_TFCAT_TIPCAP_COMLESS,
    GUID_TFCAT_TIPCAP_INPUTMODECOMPARTMENT,
    GUID_TFCAT_TIPCAP_UIELEMENTENABLED,
    GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
    GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT,
];
/// Position of the brand icon among the icon groups that `build.rs` links
/// into this DLL. Windows shows the icon in the input switcher and in the
/// taskbar's input indicator.
///
/// The profile is shared by both architectures and keeps the path of the DLL
/// registered last. The 64-bit and the 32-bit DLL carry the same icon at the
/// same position, so the order of registration does not change what is shown.
pub const BRAND_ICON_INDEX: u32 = 0;
struct RegistryKey(HKEY);
impl Drop for RegistryKey {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}
struct ComScope(bool);
impl ComScope {
    fn new() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_err() && hr != RPC_E_CHANGED_MODE {
            return Err(hr.into());
        }
        Ok(Self(hr.is_ok()))
    }
}
impl Drop for ComScope {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}
pub fn register() -> Result<()> {
    let _com = ComScope::new()?;
    let module = module_path()?;
    let mut path: Vec<u16> = module.to_string_lossy().encode_utf16().collect();
    path.push(0);
    let bytes: Vec<u8> = path.iter().flat_map(|c| c.to_le_bytes()).collect();
    let mut key = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            SERVER,
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut key,
            None,
        )
        .ok()?;
    }
    let key = RegistryKey(key);
    unsafe {
        RegSetValueExW(key.0, None, None, REG_SZ, Some(&bytes)).ok()?;
    }
    let apartment: Vec<u8> = "Apartment\0"
        .encode_utf16()
        .flat_map(|c| c.to_le_bytes())
        .collect();
    unsafe {
        RegSetValueExW(key.0, w!("ThreadingModel"), None, REG_SZ, Some(&apartment)).ok()?;
    }
    let profiles: ITfInputProcessorProfiles =
        unsafe { CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)? };
    unsafe {
        profiles.Register(&CLSID)?;
        profiles.AddLanguageProfile(
            &CLSID,
            0x0411,
            &PROFILE,
            &"Kanade".encode_utf16().collect::<Vec<_>>(),
            &path,
            BRAND_ICON_INDEX,
        )?;
        profiles.EnableLanguageProfile(&CLSID, 0x0411, &PROFILE, true)?;
    }
    let categories: ITfCategoryMgr =
        unsafe { CoCreateInstance(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER)? };
    for category in CATEGORIES {
        unsafe {
            categories.RegisterCategory(&CLSID, &category, &CLSID)?;
        }
    }
    Ok(())
}
pub fn unregister() -> Result<()> {
    unregister_with(ComScope::new(), unregister_shared, delete_class)
}

fn unregister_with(
    com: Result<ComScope>,
    remove_shared: impl FnOnce() -> Result<()>,
    remove_class: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let shared = com.and_then(|_com| remove_shared());
    // The per-view key needs no COM apartment. Always try it and keep the first error.
    let class = remove_class();
    shared.and(class)
}

fn unregister_shared() -> Result<()> {
    let mut failure = None;
    // TSF registrations are shared by both architectures; COM classes are not.
    // Check actual membership instead of hiding every E_FAIL from a second removal.
    let categories: Result<ITfCategoryMgr> =
        unsafe { CoCreateInstance(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER) };
    match categories {
        Ok(categories) => {
            for category in CATEGORIES {
                let removed = (|| unsafe {
                    if contains_class(categories.EnumItemsInCategory(&category)?)? {
                        categories.UnregisterCategory(&CLSID, &category, &CLSID)?;
                    }
                    Ok(())
                })();
                if let Err(error) = removed {
                    failure.get_or_insert(error);
                }
            }
        }
        Err(error) => {
            failure.get_or_insert(error);
        }
    }
    let removed = (|| unsafe {
        let profiles: ITfInputProcessorProfiles =
            CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
        if contains_class(profiles.EnumInputProcessorInfo()?)? {
            profiles.Unregister(&CLSID)?;
        }
        Ok(())
    })();
    if let Err(error) = removed {
        failure.get_or_insert(error);
    }
    failure.map_or(Ok(()), Err)
}

fn delete_class() -> Result<()> {
    let status = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, KEY) };
    if status != ERROR_FILE_NOT_FOUND {
        status.ok()?;
    }
    Ok(())
}

fn contains_class(entries: IEnumGUID) -> Result<bool> {
    loop {
        let mut values = [GUID::zeroed()];
        let mut fetched = 0;
        unsafe { entries.Next(&mut values, Some(&mut fetched)).ok()? };
        if fetched == 0 {
            return Ok(false);
        }
        if values.first() == Some(&CLSID) {
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn com_initialization_failure_still_removes_the_class_and_takes_precedence() {
        let mut removed_shared = false;
        let mut removed_class = false;
        let result = unregister_with(
            Err(E_OUTOFMEMORY.into()),
            || {
                removed_shared = true;
                Ok(())
            },
            || {
                removed_class = true;
                Err(E_ACCESSDENIED.into())
            },
        );
        assert!(!removed_shared);
        assert!(removed_class);
        assert_eq!(result.err().map(|error| error.code()), Some(E_OUTOFMEMORY));
    }

    #[test]
    fn class_removal_failure_surfaces_after_successful_shared_cleanup() {
        let mut removed_shared = false;
        let result = unregister_with(
            Ok(ComScope(false)),
            || {
                removed_shared = true;
                Ok(())
            },
            || Err(E_ACCESSDENIED.into()),
        );
        assert!(removed_shared);
        assert_eq!(result.err().map(|error| error.code()), Some(E_ACCESSDENIED));
    }

    #[test]
    fn registration_rehearsal_checks_the_japanese_profile_and_every_category() {
        let script = include_str!("../../../../.github/scripts/test-windows-registration.ps1");
        let missing: Vec<_> = [CLSID, PROFILE]
            .into_iter()
            .chain(CATEGORIES)
            .filter(|id| !script.contains(&format!("{{{id:?}}}")))
            .collect();
        assert!(
            missing.is_empty(),
            "missing registry checks for {missing:?}"
        );
    }
}
