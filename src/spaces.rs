//! A new window opens on an ordinary desktop, never on top of the app's own fullscreen space.
//!
//! tao builds every window with `NSWindowCollectionBehaviorDefault`. When one of the app's windows
//! is fullscreen (or a Split View tile) and that space is active, macOS puts a new window with the
//! default behaviour *into* the fullscreen space, floating over the tiles; only fullscreening and
//! un-fullscreening it moves it to a desktop. A window ordered in while it carries
//! `FullScreenNone` is refused by the fullscreen space, so macOS switches to a desktop and places
//! it there.
//!
//! So every window is built hidden ([`ShellWindow::shell_window`]) and the geometry plugin's
//! `on_window_ready` hook, which every app registers, shows it ([`show`]): borrow `FullScreenNone`, order the window in, and hand back the
//! original behaviour [`RESTORE_AFTER`] later, so the window can go fullscreen as usual. Measured
//! on macOS 27 with a fullscreen window active:
//!
//! - the borrow must be in place **before the window's first order-in** — ordering a window out
//!   and back in after it landed on the fullscreen space leaves it there;
//! - the restore must come **on a later turn of the run loop** — restoring straight after the
//!   order-in leaves the window on the fullscreen space;
//! - with nothing fullscreen, the borrow changes nothing about where the window lands.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tauri::{Runtime, WebviewWindowBuilder};

/// How long a newly shown window keeps the borrowed `FullScreenNone`. The window can't enter
/// fullscreen until then.
pub const RESTORE_AFTER: Duration = Duration::from_millis(200);

/// Labels of windows an app builds hidden on purpose, which [`show`] leaves hidden.
fn kept_hidden() -> &'static Mutex<HashSet<String>> {
    static KEPT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    KEPT.get_or_init(Default::default)
}

/// Leaves the window `label` hidden when it is built: call it before building a window that is
/// hidden on purpose (an off-screen print view), which [`show`] would otherwise put on screen,
/// since a hidden build otherwise means "built through [`ShellWindow::shell_window`]".
pub fn keep_hidden(label: impl Into<String>) {
    kept_hidden()
        .lock()
        .expect("kept-hidden set")
        .insert(label.into());
}

/// What every window builder in shell-core and its apps takes: the [`crate::focus`] policy, and a
/// hidden build that [`show`] then puts on a desktop.
pub trait ShellWindow: Sized {
    fn shell_window(self) -> Self;
}

impl<'a, R: Runtime, M: tauri::Manager<R>> ShellWindow for WebviewWindowBuilder<'a, R, M> {
    /// On a phone a window has no focus to keep or space to land on, and the builder offers
    /// neither `focused` nor `visible`: the window is built as it is.
    fn shell_window(self) -> Self {
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        return self.focused(crate::focus::focused()).visible(false);
        #[cfg(any(target_os = "ios", target_os = "android"))]
        return self;
    }
}

/// Shows a window built through [`ShellWindow::shell_window`]. Called from the geometry plugin's
/// `on_window_ready`, which Tauri runs on the main thread. A window that is already visible was
/// not built that way and is left alone, and so is one the app marked with [`keep_hidden`].
pub(crate) fn show<R: Runtime>(window: &tauri::Window<R>) {
    if window.is_visible().unwrap_or(true) {
        return;
    }
    if kept_hidden()
        .lock()
        .expect("kept-hidden set")
        .remove(window.label())
    {
        return;
    }
    #[cfg(target_os = "macos")]
    if let Some(kept) = macos::order_in_on_desktop(window) {
        let later = window.clone();
        std::thread::spawn(move || {
            std::thread::sleep(RESTORE_AFTER);
            let target = later.clone();
            let _ = later.run_on_main_thread(move || macos::set_behaviour(&target, kept));
        });
        return;
    }
    let _ = window.show();
}

/// The collection behaviour a window carries while it is ordered in: its own, with every
/// fullscreen role swapped for `FullScreenNone`.
#[cfg(target_os = "macos")]
fn borrowed(kept: usize) -> usize {
    use objc2_app_kit::NSWindowCollectionBehavior as B;
    let roles = B::FullScreenPrimary | B::FullScreenAuxiliary | B::FullScreenAllowsTiling;
    (kept & !roles.0) | B::FullScreenNone.0
}

#[cfg(target_os = "macos")]
mod macos {
    use objc2_app_kit::{NSWindow, NSWindowCollectionBehavior};

    fn ns_window<R: tauri::Runtime>(window: &tauri::Window<R>) -> Option<&NSWindow> {
        let ptr = window.ns_window().ok()? as *const NSWindow;
        // SAFETY: tao's live NSWindow for this window, used on the main thread while `window`
        // holds it open.
        unsafe { ptr.as_ref() }
    }

    /// Orders `window` in with the borrowed behaviour, returning the behaviour to restore.
    pub(super) fn order_in_on_desktop<R: tauri::Runtime>(
        window: &tauri::Window<R>,
    ) -> Option<usize> {
        let ns = ns_window(window)?;
        let kept = ns.collectionBehavior().0;
        ns.setCollectionBehavior(NSWindowCollectionBehavior(super::borrowed(kept)));
        if crate::focus::focused() {
            ns.makeKeyAndOrderFront(None);
        } else {
            ns.orderFront(None);
        }
        Some(kept)
    }

    pub(super) fn set_behaviour<R: tauri::Runtime>(window: &tauri::Window<R>, raw: usize) {
        if let Some(ns) = ns_window(window) {
            ns.setCollectionBehavior(NSWindowCollectionBehavior(raw));
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::borrowed;
    use objc2_app_kit::NSWindowCollectionBehavior as B;

    #[test]
    fn borrowed_swaps_every_fullscreen_role_for_none_and_keeps_the_rest() {
        assert_eq!(borrowed(B::Default.0), B::FullScreenNone.0);
        assert_eq!(
            borrowed((B::FullScreenPrimary | B::CanJoinAllSpaces).0),
            (B::FullScreenNone | B::CanJoinAllSpaces).0
        );
        assert_eq!(
            borrowed((B::FullScreenAuxiliary | B::FullScreenAllowsTiling | B::Managed).0),
            (B::FullScreenNone | B::Managed).0
        );
    }
}
