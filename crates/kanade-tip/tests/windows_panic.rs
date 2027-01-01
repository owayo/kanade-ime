// SPDX-License-Identifier: MIT
//! Exercise the actual DLL and a Rust host with a separate panic hook.
#![cfg(windows)]
use kanade_ipc::frontend_panic::FILES;
use std::{ffi::c_void, path::PathBuf, process::Command, time::Duration};
use windows::{
    Win32::{
        Foundation::{E_UNEXPECTED, FreeLibrary, HMODULE, LPARAM, S_FALSE, S_OK, WPARAM},
        System::{
            Com::IClassFactory,
            LibraryLoader::{GetProcAddress, LoadLibraryW},
        },
        UI::TextServices::ITfKeyEventSink,
    },
    core::{GUID, HRESULT, HSTRING, Interface, PCSTR, s},
};

const CLASS: GUID = GUID::from_u128(0x6dafa84e_c56a_42be_983e_0d18f3dc5b21);

/// What `GetProcAddress` returns, before it is given its own type.
type Export = unsafe extern "system" fn() -> isize;
type GetClass = unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
type CanUnload = unsafe extern "system" fn() -> HRESULT;
type PanicIn = unsafe extern "system" fn(u32);
type Reported = unsafe extern "system" fn() -> u64;

/// The input DLL as a host loads it, with the exports of the probe build.
struct Dll {
    module: HMODULE,
    get_class: GetClass,
    can_unload: CanUnload,
    /// The call of this thread that follows `skipped` others panics.
    panic_in: PanicIn,
    /// The file and the line that were reported to the engine.
    reported: Reported,
}

impl Dll {
    unsafe fn load(path: &HSTRING) -> Self {
        use std::mem::transmute;
        unsafe {
            let module = LoadLibraryW(path).unwrap();
            let export = |name: PCSTR| GetProcAddress(module, name).unwrap();
            Self {
                module,
                get_class: transmute::<Export, GetClass>(export(s!("DllGetClassObject"))),
                can_unload: transmute::<Export, CanUnload>(export(s!("DllCanUnloadNow"))),
                panic_in: transmute::<Export, PanicIn>(export(s!("KanadeTestPanicIn"))),
                reported: transmute::<Export, Reported>(export(s!("KanadeTestReported"))),
            }
        }
    }

    unsafe fn factory(&self) -> Result<IClassFactory, HRESULT> {
        let mut factory = std::ptr::null_mut();
        let result = unsafe { (self.get_class)(&CLASS, &IClassFactory::IID, &mut factory) };
        if result.is_err() {
            assert!(factory.is_null());
            return Err(result);
        }
        Ok(unsafe { IClassFactory::from_raw(factory) })
    }

    unsafe fn unload(self) {
        unsafe { FreeLibrary(self.module) }.unwrap();
    }
}

fn run_host(path: PathBuf) {
    std::panic::set_hook(Box::new(|panic| {
        eprintln!("host hook: line {:?}", panic.location().map(|l| l.line()));
    }));
    let path = HSTRING::from(path.as_os_str());
    unsafe {
        let dll = Dll::load(&path);
        let factory = dll.factory().unwrap();

        // An export. The host hears of a failure, and the engine of the place.
        (dll.panic_in)(0);
        assert_eq!(dll.factory().err(), Some(E_UNEXPECTED));
        let place = (dll.reported)();
        let (file, line) = ((place >> 32) as usize, place as u32);
        assert_eq!(FILES[file - 1], "kanade-tip/src/native/entry.rs");
        assert!(line > 0);

        // The methods of COM objects.
        (dll.panic_in)(0);
        assert!(factory.LockServer(true).is_err());
        (dll.panic_in)(0);
        assert!(factory.CreateInstance::<_, ITfKeyEventSink>(None).is_err());
        let keys: ITfKeyEventSink = factory.CreateInstance(None).unwrap();
        assert_eq!((dll.can_unload)(), S_FALSE);
        let (key, press) = (WPARAM(0x41), LPARAM(1));
        for _ in 0..2 {
            (dll.panic_in)(0);
            assert!(!keys.OnTestKeyDown(None, key, press).unwrap().as_bool());
            assert!(!keys.OnKeyDown(None, key, press).unwrap().as_bool());
            assert!(!keys.OnKeyUp(None, key, press).unwrap().as_bool());
        }
        assert!(std::panic::catch_unwind(|| panic!("host during use")).is_err());
        drop((keys, factory));
        // The second panic still waits: a text service that was given up runs
        // nothing. It meets this call, whose answer then keeps the DLL.
        assert_eq!((dll.can_unload)(), S_FALSE);
        assert_eq!((dll.can_unload)(), S_OK);
        dll.unload();

        // A host can unload the DLL while the report is on its way.
        for _ in 0..20 {
            let dll = Dll::load(&path);
            drop(dll.factory().unwrap());
            (dll.panic_in)(0);
            assert!(dll.factory().is_err());
            dll.unload();
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(std::panic::catch_unwind(|| panic!("host after unload")).is_err());
}

#[test]
fn a_panic_ends_in_the_dll_and_only_a_debug_build_prints_it() {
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
        // A panic that nothing catches ends this process with 0xC0000409.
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
