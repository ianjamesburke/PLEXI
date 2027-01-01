//! Programs of the user's own that Plexi starts.

/// Open `path` in the system's default text editor, without waiting for it.
pub(crate) fn open_in_text_editor(path: &std::path::Path) -> std::io::Result<()> {
    let mut command = if cfg!(target_os = "macos") {
        let mut open = crate::host::env::command("open");
        open.arg("-t");
        open
    } else if cfg!(windows) {
        crate::host::env::command("notepad")
    } else {
        crate::host::env::command("xdg-open")
    };
    let mut child = command.arg(path).spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}
