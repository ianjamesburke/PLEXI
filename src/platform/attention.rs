//! Bringing the app to the front. Tests never touch the operating system.

/// Let the launched process transfer activation authority before host IPC.
/// Selector probing keeps this safe on macOS versions before 14.
pub(crate) fn yield_activation_to_host(pid: u32) -> bool {
    #[cfg(target_os = "macos")]
    if !cfg!(test) {
        use objc2::runtime::NSObjectProtocol;
        use objc2_app_kit::{NSApplication, NSRunningApplication};
        if let (Some(mtm), Ok(pid)) = (objc2::MainThreadMarker::new(), i32::try_from(pid)) {
            let app = NSApplication::sharedApplication(mtm);
            if app.respondsToSelector(objc2::sel!(yieldActivationToApplication:)) {
                if let Some(host) =
                    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
                {
                    // SAFETY: the selector was checked at runtime, and both
                    // application objects are valid on the main thread.
                    unsafe {
                        let _: () = objc2::msg_send![&*app, yieldActivationToApplication: &*host];
                    }
                    log::info!("host_startup: yielded activation to live host pid={pid}");
                    return true;
                }
            }
        }
    }
    #[cfg(windows)]
    if !cfg!(test) {
        // SAFETY: takes a process id and no pointers.
        let allowed = unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid)
        };
        if allowed != 0 {
            log::info!("host_startup: live host pid={pid} may take the foreground");
            return true;
        }
    }
    log::info!("host_startup: activation yield not available for live host pid={pid}");
    false
}

/// A process started in its own group, as `plexi host start` does, ignores
/// Ctrl+C, and so would every shell it starts. Turn it back on.
pub(crate) fn let_shells_take_ctrl_c() {
    #[cfg(windows)]
    // SAFETY: no handler is passed; this only clears the inherited flag.
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0);
    }
}

#[cfg(test)]
mod activation_tests {
    #[test]
    fn activation_yield_is_skipped_without_native_side_effects_in_tests() {
        assert!(!super::yield_activation_to_host(4242));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn activation_yield_is_unavailable_off_macos() {
        assert!(!super::yield_activation_to_host(std::process::id()));
    }
}

pub(crate) fn activate() {
    #[cfg(target_os = "macos")]
    if !cfg!(test) {
        if let Some(mtm) = objc2::MainThreadMarker::new() {
            #[allow(deprecated)]
            objc2_app_kit::NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
        }
    }
}
