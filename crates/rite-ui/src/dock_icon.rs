//! The Dock icon on macOS (ticket 400). The installer puts riteui in
//! KanRite.app (ticket 444), which has its own icon; a build run from a
//! clone is a bare program, so macOS has nowhere to read an icon from and
//! shows a generic one. The program hands it its own.

use objc2::{AllocAnyThread, MainThreadMarker};
use objc2_app_kit::{NSApplication, NSImage};
use objc2_foundation::NSData;

/// `icons/icon.png` at 412 of 512 pixels: the margin macOS icons have, so it
/// sits in the Dock at the same size as its neighbours.
const ICON: &[u8] = include_bytes!("../icons/dock.png");

/// Call from the main thread once the application exists (Tauri's `setup`).
pub fn set() {
    let Some(main_thread) = MainThreadMarker::new() else {
        return;
    };
    let data = NSData::with_bytes(ICON);
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
        return;
    };
    // SAFETY: on the main thread, with an image that was decoded.
    unsafe { NSApplication::sharedApplication(main_thread).setApplicationIconImage(Some(&image)) };
}
