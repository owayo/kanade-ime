//! Windows maps `ms-settings:keyboard-advanced` to Language & region.
//! Start at Typing and follow only its Advanced keyboard settings link.
//! If the Settings UI changes, leave the user on Typing.
use std::time::{Duration, Instant};
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_SUCCESS, HWND},
        Storage::Packaging::Appx::GetPackageFamilyName,
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
            Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
            Variant::VARIANT,
        },
        UI::{
            Accessibility::{
                CUIAutomation8, IUIAutomation2, IUIAutomationElement, IUIAutomationInvokePattern,
                TreeScope_Children, TreeScope_Descendants, UIA_AutomationIdPropertyId,
                UIA_ButtonControlTypeId, UIA_InvokePatternId,
            },
            WindowsAndMessaging::{FindWindowExW, GetForegroundWindow, GetWindowThreadProcessId},
        },
    },
    core::{PWSTR, w},
};

const ADVANCED: &str = "SystemSettings_Keyboard_Additional_Settings_DeviceTyping_ButtonEntityItem";
const SETTINGS: &str = "windows.immersivecontrolpanel_cw5n1h2txyewy";

pub(super) fn show_advanced_settings() {
    // Keep UI Automation in its own COM apartment, off the GPUI event loop.
    let _ = std::thread::Builder::new().spawn(|| unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() {
            let _ = follow_link();
            CoUninitialize();
        }
    });
}

fn process_id(window: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    pid
}

fn is_settings(pid: u32) -> bool {
    let mut family = [0u16; 128];
    let mut len = family.len() as u32;
    // SAFETY: The buffer length is in UTF-16 code units, including the terminator.
    let status = unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let status = GetPackageFamilyName(process, &mut len, Some(PWSTR(family.as_mut_ptr())));
        let _ = CloseHandle(process);
        status
    };
    status == ERROR_SUCCESS
        && family
            .get(..len.saturating_sub(1) as usize)
            .is_some_and(|name| name.iter().copied().eq(SETTINGS.encode_utf16()))
}

fn keyboard_button(
    automation: &IUIAutomation2,
    window: HWND,
    pid: u32,
) -> windows::core::Result<Option<IUIAutomationInvokePattern>> {
    let find = |parent: &IUIAutomationElement, scope, id: &str| unsafe {
        let condition =
            automation.CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(id))?;
        parent.FindFirst(scope, &condition)
    };
    // The same button ID occurs on many rows. Limit the search to the
    // immediate children of the exact row, independently of display language.
    unsafe {
        let page = automation.ElementFromHandle(window)?;
        let row = find(&page, TreeScope_Descendants, ADVANCED)?;
        let button = find(&row, TreeScope_Children, "EntityItemButton")?;
        if button.CurrentProcessId()? as u32 != pid
            || button.CurrentControlType()? != UIA_ButtonControlTypeId
            || !button.CurrentIsEnabled()?.as_bool()
        {
            return Ok(None);
        }
        button.GetCurrentPatternAs(UIA_InvokePatternId).map(Some)
    }
}

fn follow_link() -> windows::core::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
    // SAFETY: The caller initialized COM on this thread. All interfaces are
    // dropped before it uninitializes the apartment.
    let automation: IUIAutomation2 =
        unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)? };
    unsafe {
        automation.SetConnectionTimeout(500)?;
        automation.SetTransactionTimeout(500)?;
    }
    let mut target = None;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(80));
        let foreground = unsafe { GetForegroundWindow() };
        match destination(target, foreground, process_id(foreground)) {
            Destination::Wait => continue,
            Destination::Stop => break,
            Destination::Inspect => target = Some(foreground),
        }
        // ApplicationFrameHost can own the frame. Its CoreWindow belongs
        // to the Settings package and exposes the navigation controls.
        let core = unsafe {
            FindWindowExW(
                Some(foreground),
                None,
                w!("Windows.UI.Core.CoreWindow"),
                None,
            )
        }
        .unwrap_or(foreground);
        let pid = process_id(core);
        // On a cold start the frame can be visible before it receives
        // its CoreWindow. Wait on this frame only, without reading its UI.
        if !is_settings(pid) {
            continue;
        }
        if let Ok(Some(link)) = keyboard_button(&automation, core, pid) {
            if Instant::now() < deadline && unsafe { GetForegroundWindow() } == foreground {
                // Never retry an invocation, even if its result is unknown.
                unsafe { link.Invoke()? };
            }
            break;
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Destination {
    Wait,
    Inspect,
    Stop,
}

fn destination(target: Option<HWND>, foreground: HWND, pid: u32) -> Destination {
    if target.is_some_and(|previous| previous != foreground) {
        Destination::Stop
    } else if foreground.is_invalid() || pid == std::process::id() {
        Destination::Wait
    } else {
        Destination::Inspect
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_for_the_first_frame_and_never_follow_focus_to_another_window() {
        use Destination::*;
        let own = HWND(1 as _);
        let frame = HWND(2 as _);
        let other = HWND(3 as _);
        let pid = std::process::id();
        assert_eq!(destination(None, own, pid), Wait);
        assert_eq!(destination(None, HWND::default(), 0), Wait);
        assert_eq!(destination(None, frame, pid + 1), Inspect);
        assert_eq!(destination(Some(frame), frame, pid + 1), Inspect);
        assert_eq!(destination(Some(frame), other, pid + 1), Stop);
        assert_eq!(destination(Some(frame), own, pid), Stop);
        assert_eq!(destination(Some(frame), HWND::default(), 0), Stop);
    }
}
