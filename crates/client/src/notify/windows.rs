//! Windows names a toast's sender by its AppUserModelID. notify-rust borrows
//! PowerShell's when none is given, so toasts said "Windows PowerShell" with its icon.
//! An app without an MSIX package gets its own name and icon by registering an ID under
//! the person's own classes: no shortcut, no admin rights. Written again at every start
//! (the same values, so nothing piles up); the installer deletes the key on uninstall
//! (deploy/release/rusttalk.iss).

use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use ::windows::{
    Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW},
    core::HSTRING,
};
use anyhow::Result;

/// Our toasts' AppUserModelID; keep it in step with rusttalk.iss.
const APP_ID: &str = "RustTalk.Client";
/// The icon Windows reads for the toast, written into the settings folder.
const ICON_FILE: &str = "notification-icon.png";

static REGISTERED: AtomicBool = AtomicBool::new(false);

/// The ID to show toasts with. `None` until it is registered: Windows drops toasts of an
/// unknown ID, and PowerShell's name beats no toast.
pub fn app_id() -> Option<&'static str> {
    REGISTERED.load(Ordering::Relaxed).then_some(APP_ID)
}

/// Register our name and icon for toasts; a failure only keeps PowerShell's.
pub fn register(config: &Path) {
    match try_register(config) {
        Ok(()) => REGISTERED.store(true, Ordering::Relaxed),
        Err(error) => tracing::warn!(%error, "registering the notification name failed"),
    }
}

fn try_register(config: &Path) -> Result<()> {
    let icon = std::path::absolute(config.join(ICON_FILE))?;
    let png = include_bytes!("../../assets/rusttalk.png");
    if fs::read(&icon).ok().as_deref() != Some(png.as_slice()) {
        fs::write(&icon, png)?;
    }
    let (key, values) = entry(&icon);
    for (name, data) in values {
        set(&key, name, &data)?;
    }
    Ok(())
}

/// The registry key under HKEY_CURRENT_USER and its string values.
fn entry(icon: &Path) -> (String, [(&'static str, String); 2]) {
    (
        format!(r"Software\Classes\AppUserModelId\{APP_ID}"),
        [
            ("DisplayName", "RustTalk".to_owned()),
            ("IconUri", icon.display().to_string()),
        ],
    )
}

fn set(key: &str, name: &str, data: &str) -> Result<()> {
    let wide: Vec<u16> = data.encode_utf16().chain([0]).collect();
    let bytes = u32::try_from(wide.len() * 2)?;
    // SAFETY: `wide` is a NUL-terminated UTF-16 string of `bytes` bytes and outlives
    // the call, which copies it.
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(name),
            REG_SZ.0,
            Some(wide.as_ptr().cast()),
            bytes,
        )
    }
    .ok()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_name_and_icon_under_the_users_classes() {
        let icon = Path::new(r"C:\Users\ada\AppData\Roaming\RustTalk\notification-icon.png");
        let (key, values) = entry(icon);
        assert_eq!(key, r"Software\Classes\AppUserModelId\RustTalk.Client");
        assert_eq!(
            values,
            [
                ("DisplayName", "RustTalk".to_owned()),
                ("IconUri", icon.display().to_string()),
            ]
        );
    }
}
