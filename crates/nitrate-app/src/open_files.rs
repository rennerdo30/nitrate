//! Files opened from Finder (double click, "Open With", the Dock icon).
//!
//! macOS does not pass them on the command line: it calls the application
//! delegate's `application:openURLs:`. At launch that happens before the
//! event loop reports `resumed`, so a double-clicked file is known before the
//! window is created. winit owns the delegate and has no event for this, so
//! the method is added to winit's delegate class.

use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{MainThreadMarker, sel};
use objc2_app_kit::NSApplication;
use objc2_foundation::{NSArray, NSURL};
use std::sync::Mutex;

type Notify = Box<dyn Fn() + Send>;

static OPENED: Mutex<Option<String>> = Mutex::new(None);
static NOTIFY: Mutex<Option<Notify>> = Mutex::new(None);

/// The file to open, if Finder asked for one since the last call.
pub fn take() -> Option<String> {
    OPENED.lock().unwrap_or_else(|p| p.into_inner()).take()
}

/// Starts listening. Call it on the main thread after the event loop exists
/// and before it runs. `notify` runs whenever [`take`] has something.
pub fn listen(notify: impl Fn() + Send + 'static) -> Result<(), String> {
    /// `void (id self, SEL _cmd, NSApplication *, NSArray<NSURL *> *)`
    const TYPES: &std::ffi::CStr = c"v@:@@";
    let mtm = MainThreadMarker::new().ok_or("not on the main thread")?;
    *NOTIFY.lock().unwrap_or_else(|p| p.into_inner()) = Some(Box::new(notify));

    let app = NSApplication::sharedApplication(mtm);
    let delegate = app.delegate().ok_or("no application delegate")?;
    let class: *const AnyClass = AsRef::<AnyObject>::as_ref(&*delegate).class();
    let method: extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, *mut NSArray<NSURL>) = open_urls;
    // SAFETY: a registered class, a method that matches `TYPES`, and a class
    // that does not implement it yet (class_addMethod refuses otherwise).
    let added = unsafe {
        let imp: Imp = std::mem::transmute(method);
        objc2::ffi::class_addMethod(class.cast_mut(), sel!(application:openURLs:), imp, TYPES.as_ptr())
    };
    if !added.as_bool() {
        return Err("the application delegate already handles files".into());
    }
    // AppKit looks up what a delegate can do when it is set.
    app.setDelegate(None);
    app.setDelegate(Some(&delegate));
    Ok(())
}

extern "C-unwind" fn open_urls(_: *mut AnyObject, _: Sel, _: *mut AnyObject, urls: *mut NSArray<NSURL>) {
    // SAFETY: AppKit passes a valid array for the duration of the call.
    let Some(urls) = (unsafe { urls.as_ref() }) else { return };
    let Some(path) = urls.iter().find_map(|url| if url.isFileURL() { url.path() } else { None }) else { return };
    *OPENED.lock().unwrap_or_else(|p| p.into_inner()) = Some(path.to_string());
    if let Some(notify) = &*NOTIFY.lock().unwrap_or_else(|p| p.into_inner()) {
        notify();
    }
}
