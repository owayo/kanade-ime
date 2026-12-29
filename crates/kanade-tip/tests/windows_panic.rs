// SPDX-License-Identifier: MIT
//! Exercise the actual DLL and a Rust host with a separate panic hook.
#![cfg(windows)]
use std::{ffi::c_void, path::PathBuf, process::Command};
use windows::{
    Win32::{
        Foundation::FreeLibrary,
        System::{
            Com::IClassFactory,
            LibraryLoader::{GetProcAddress, LoadLibraryW},
        },
    },
    core::{GUID, HRESULT, HSTRING, Interface, s},
};

fn run_host(dll: PathBuf) {
    std::panic::set_hook(Box::new(|_| eprintln!("host hook")));
    unsafe {
        let module = LoadLibraryW(&HSTRING::from(dll.as_os_str())).unwrap();
        let get_class: unsafe extern "system" fn(
            *const GUID,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT =
            std::mem::transmute(GetProcAddress(module, s!("DllGetClassObject")).unwrap());
        let probe: unsafe extern "system" fn() -> bool =
            std::mem::transmute(GetProcAddress(module, s!("KanadeTestPanic")).unwrap());
        let class = GUID::from_u128(0x6dafa84e_c56a_42be_983e_0d18f3dc5b21);
        let mut factory = std::ptr::null_mut();
        get_class(&class, &IClassFactory::IID, &mut factory)
            .ok()
            .unwrap();
        assert!(probe());
        assert!(std::panic::catch_unwind(|| panic!("host during use")).is_err());
        drop(IClassFactory::from_raw(factory));
        FreeLibrary(module).unwrap();
    }
    assert!(std::panic::catch_unwind(|| panic!("host after unload")).is_err());
}

#[test]
fn only_the_release_dll_suppresses_its_own_panic_message() {
    const CHILD: &str = "KANADE_TEST_TIP_PANIC";
    let target = env!("KANADE_TIP_TARGET");
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("panic-probe");
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    if std::env::var_os(CHILD).is_some() {
        return run_host(dir.join(target).join(profile).join("kanade_tip.dll"));
    }
    // Build both hook policies with the same dependencies on a debug test run.
    for debug in [false, true] {
        let mut build = Command::new(env!("CARGO"));
        build
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args([
                "rustc",
                "--locked",
                "--lib",
                "--target",
                target,
                "--target-dir",
            ])
            .arg(&dir);
        if !cfg!(debug_assertions) {
            build.arg("--release");
        }
        let status = build
            .args(["--", "--cfg", "kanade_tip_panic_probe"])
            .arg(format!("-Cdebug-assertions={debug}"))
            .status()
            .unwrap();
        assert!(status.success());
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("--nocapture")
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.matches("host hook").count(), 2);
        assert_eq!(stderr.contains("synthetic TIP panic"), debug);
    }
}
