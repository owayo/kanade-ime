// SPDX-License-Identifier: MIT
//! Read the built settings executable without starting the application.
#![cfg(all(windows, feature = "native"))]

use windows::{
    Win32::{
        Foundation::FreeLibrary,
        System::LibraryLoader::{
            LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE, LoadLibraryExW,
        },
        UI::WindowsAndMessaging::{DestroyIcon, HICON, IMAGE_ICON, LR_DEFAULTSIZE, LoadImageW},
    },
    core::{HSTRING, PCWSTR},
};

#[test]
fn settings_has_the_icon_group_requested_by_gpui() {
    let path = HSTRING::from(env!("CARGO_BIN_EXE_kanade-ui"));
    // SAFETY: Load only the resources. The numeric resource ID is the one
    // requested by GPUI. These handles are private to the test (no LR_SHARED).
    unsafe {
        let module = LoadLibraryExW(
            &path,
            None,
            LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
        )
        .unwrap();
        for size in [0, 16, 20, 24, 32, 40, 48, 64, 256] {
            let handle = LoadImageW(
                Some(module.into()),
                PCWSTR(std::ptr::without_provenance(1)),
                IMAGE_ICON,
                size,
                size,
                LR_DEFAULTSIZE,
            )
            .expect("missing settings icon group 1");
            DestroyIcon(HICON(handle.0)).unwrap();
        }
        FreeLibrary(module).unwrap();
    }
}
