//! What the phone's system does where a desktop has a loopback port, a
//! command and a clipboard library: the sign-in sheet, opening a link,
//! the pasteboard, Quick Look and the share sheet.
//!
//! Signing in is the system's sheet, `ASWebAuthenticationSession`: a
//! Safari-backed sheet that opens the issuer, shares Safari's cookies, and
//! calls back with the redirect once the issuer sends the browser to the
//! app's scheme. A loopback port is no use here: the app is suspended
//! while the sheet is up. The sheet's code is Task's iPhone app's
//! (`apps/task/src/platform/ios.rs`), as it built and ran there.
//!
//! Everything here runs on the main thread (UIKit's) and says so when it
//! is not.

use std::path::Path;
use std::sync::{Arc, Mutex};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
// `AnyThread` for allocating the session, `MainThreadOnly` for the context
// provider class the protocol makes main-thread-only.
use objc2::{AnyThread as _, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_authentication_services::{
    ASPresentationAnchor, ASWebAuthenticationPresentationContextProviding,
    ASWebAuthenticationSession,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSObject, NSObjectProtocol, NSString, NSURL,
};
use objc2_ui_kit::{
    UIActivityViewController, UIApplication, UIDocumentInteractionController,
    UIDocumentInteractionControllerDelegate, UIPasteboard, UIViewController,
};

define_class!(
    /// Tells the session which window to present its sheet over. Required on
    /// iOS 13+; without it `start` fails with "presentation context invalid".
    #[unsafe(super(NSObject))]
    // The protocol is main-thread-only (it hands out UI), so the class
    // conforming to it must be too.
    #[thread_kind = MainThreadOnly]
    #[name = "DriveAuthPresentationContext"]
    struct PresentationContext;

    unsafe impl NSObjectProtocol for PresentationContext {}

    unsafe impl ASWebAuthenticationPresentationContextProviding for PresentationContext {
        #[unsafe(method_id(presentationAnchorForWebAuthenticationSession:))]
        // `keyWindow`/`windows` are deprecated in favour of scenes; this app
        // has one scene and one window, and the deprecated pair is the one
        // that needs no scene bookkeeping.
        #[allow(deprecated)]
        fn anchor(&self, _session: &ASWebAuthenticationSession) -> Retained<ASPresentationAnchor> {
            // This delegate method is invoked on the main thread.
            let mtm =
                MainThreadMarker::new().expect("presentation anchor asked off the main thread");
            let app = UIApplication::sharedApplication(mtm);
            let window = app
                .keyWindow()
                .or_else(|| app.windows().firstObject())
                .expect("an application window to present the sign-in over");
            // `ASPresentationAnchor` is `UIWindow` on iOS; the bindings spell
            // the alias as `NSObject`, which a `UIWindow` is.
            unsafe { Retained::cast_unchecked(window) }
        }
    }
);

impl PresentationContext {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

/// The most recent session and its context provider, kept alive at least
/// until the next sign-in: a released `ASWebAuthenticationSession` dismisses
/// itself mid-flow.
struct Live {
    _session: Retained<ASWebAuthenticationSession>,
    _context: Retained<PresentationContext>,
}

// SAFETY: the retained objects are only touched from the main thread; the
// mutex exists to hand the pair between the start and completion call sites,
// both of which run there.
unsafe impl Send for Live {}

static LIVE: Mutex<Option<Live>> = Mutex::new(None);

/// Open `url` in the system's sheet, which hands back what the browser is
/// sent to on `scheme`; `done` is called once with that callback URL, or why
/// there is none.
pub(crate) fn authenticate(
    url: &str,
    scheme: &str,
    done: Box<dyn FnOnce(Result<String, String>) + Send + 'static>,
) {
    let Some(mtm) = MainThreadMarker::new() else {
        done(Err("sign-in must start on the main thread".to_owned()));
        return;
    };
    let Some(ns_url) = NSURL::URLWithString(&NSString::from_str(url)) else {
        done(Err("the authorize URL did not parse".to_owned()));
        return;
    };
    let scheme = NSString::from_str(scheme);

    let done = Arc::new(Mutex::new(Some(done)));
    let handler = RcBlock::new(move |callback: *mut NSURL, error: *mut NSError| {
        let outcome = if !callback.is_null() {
            // SAFETY: non-null, handed to us for the duration of the call by
            // the framework.
            let url = unsafe { &*callback };
            url.absoluteString()
                .map(|text| text.to_string())
                .ok_or_else(|| "the callback URL had no string form".to_owned())
        } else if !error.is_null() {
            let error = unsafe { &*error };
            // Code 1 is ASWebAuthenticationSessionErrorCanceledLogin: the
            // person dismissed the sheet (`auth::sheet::CANCELLED`).
            if error.code() == 1 {
                Err("sign-in cancelled".to_owned())
            } else {
                Err(error.localizedDescription().to_string())
            }
        } else {
            Err("the sign-in ended without a result".to_owned())
        };
        if let Some(done) = done.lock().ok().and_then(|mut done| done.take()) {
            done(outcome);
        }
        // Deliberately NOT releasing `LIVE` here: this block is retained by
        // the session it would release. The next sign-in replaces the pair.
    });

    // `RcBlock` derefs to the block the framework wants a pointer to; the
    // session copies/retains it, so `handler` may drop at the end of this call.
    let handler_ptr = std::ptr::from_ref(&*handler).cast_mut();
    // The scheme form runs on every iOS this app supports and is what the
    // issuer's registration matches.
    #[allow(deprecated)]
    let session = unsafe {
        ASWebAuthenticationSession::initWithURL_callbackURLScheme_completionHandler(
            ASWebAuthenticationSession::alloc(),
            &ns_url,
            Some(&scheme),
            handler_ptr,
        )
    };
    let context = PresentationContext::new(mtm);
    unsafe {
        session.setPresentationContextProvider(Some(ProtocolObject::from_ref(&*context)));
        // Share Safari's cookies: that is what makes one sign-in at the
        // issuer cover every FastTrackStudio app on the device.
        session.setPrefersEphemeralWebBrowserSession(false);
    }
    let started = unsafe { session.start() };
    if started {
        if let Ok(mut live) = LIVE.lock() {
            *live = Some(Live {
                _session: session,
                _context: context,
            });
        }
    }
}

/// Open a link the system's way: a web link goes to Safari.
pub(crate) fn open_url(url: &str) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(target) = NSURL::URLWithString(&NSString::from_str(url)) else {
        return;
    };
    let app = UIApplication::sharedApplication(mtm);
    // SAFETY: a URL and no options; no completion is asked for.
    unsafe { app.openURL_options_completionHandler(&target, &NSDictionary::new(), None) };
}

/// Text to the system pasteboard.
pub(crate) fn copy_text(text: &str) -> bool {
    let board = UIPasteboard::generalPasteboard();
    // SAFETY: a string, which is what the pasteboard takes.
    unsafe { board.setString(Some(&NSString::from_str(text))) };
    true
}

/// The screen to show something over: the topmost one of the app's window.
#[allow(deprecated)]
fn top_view_controller(mtm: MainThreadMarker) -> Result<Retained<UIViewController>, String> {
    let app = UIApplication::sharedApplication(mtm);
    let window = app
        .keyWindow()
        .or_else(|| app.windows().firstObject())
        .ok_or("the app has no window to show this over")?;
    let mut top: Retained<UIViewController> = window
        .rootViewController()
        .ok_or("the app's window has no screen to show this over")?;
    while let Some(next) = top.presentedViewController() {
        top = next;
    }
    Ok(top)
}

/// The system's share sheet for the file at `path`: Save to Files, AirDrop,
/// Open in another app, print, whatever the person has. Presented over the
/// topmost screen of the app's window.
///
/// # Errors
///
/// Why there is no sheet: not on the main thread, or no window to put it
/// over.
pub(crate) fn share_file(path: &Path) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("the share sheet opens on the main thread")?;
    let path = path.to_str().ok_or("the file's path is not text")?;
    let file = NSURL::fileURLWithPath(&NSString::from_str(path));
    share_item(mtm, file)
}

pub(crate) fn share_url(address: &str) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("the share sheet opens on the main thread")?;
    let url = NSURL::URLWithString(&NSString::from_str(address)).ok_or("invalid link")?;
    share_item(mtm, url)
}

fn share_item(mtm: MainThreadMarker, file: Retained<NSURL>) -> Result<(), String> {
    // An `NSURL` is an `NSObject`, which is all the sheet asks of an item.
    let item: Retained<AnyObject> = unsafe { Retained::cast_unchecked(file) };
    let items = NSArray::from_retained_slice(&[item]);
    // SAFETY: the items are URLs, which the sheet takes.
    let sheet = unsafe {
        UIActivityViewController::initWithActivityItems_applicationActivities(
            UIActivityViewController::alloc(mtm),
            &items,
            None,
        )
    };
    let top = top_view_controller(mtm)?;
    // An iPad shows the sheet as a popover, which crashes without an anchor:
    // the middle of the screen.
    if let Some(popover) = sheet.popoverPresentationController() {
        if let Some(view) = top.view() {
            let bounds = view.bounds();
            popover.setSourceView(Some(&view));
            popover.setSourceRect(CGRect::new(
                CGPoint::new(bounds.size.width / 2.0, bounds.size.height / 2.0),
                CGSize::new(0.0, 0.0),
            ));
        }
    }
    top.presentViewController_animated_completion(&sheet, true, None);
    Ok(())
}

define_class!(
    /// Tells Quick Look which screen to come up over.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DriveQuickLookDelegate"]
    struct QuickLookDelegate;

    unsafe impl NSObjectProtocol for QuickLookDelegate {}

    unsafe impl UIDocumentInteractionControllerDelegate for QuickLookDelegate {
        #[unsafe(method_id(documentInteractionControllerViewControllerForPreview:))]
        fn preview_over(
            &self,
            _controller: &UIDocumentInteractionController,
        ) -> Retained<UIViewController> {
            // This delegate method is invoked on the main thread.
            let mtm = MainThreadMarker::new().expect("Quick Look asked off the main thread");
            top_view_controller(mtm).expect("a screen to show Quick Look over")
        }
    }
);

impl QuickLookDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

/// The Quick Look on screen and its delegate (which the controller only
/// holds weakly), kept until the next one replaces them.
struct Looking {
    _controller: Retained<UIDocumentInteractionController>,
    _delegate: Retained<QuickLookDelegate>,
}

// SAFETY: only touched from the main thread, as `Live`.
unsafe impl Send for Looking {}

static LOOKING: Mutex<Option<Looking>> = Mutex::new(None);

/// Quick Look for the file at `path`, full screen over the app: pictures,
/// PDFs, audio, video, text and the office formats, with the share button
/// of the system's own viewer. A file the system cannot show goes to the
/// share sheet instead.
///
/// # Errors
///
/// As [`share_file`].
pub(crate) fn preview_file(path: &Path) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("Quick Look opens on the main thread")?;
    let text = path.to_str().ok_or("the file's path is not text")?;
    let file = NSURL::fileURLWithPath(&NSString::from_str(text));
    let controller = UIDocumentInteractionController::interactionControllerWithURL(&file, mtm);
    let delegate = QuickLookDelegate::new(mtm);
    controller.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    if controller.presentPreviewAnimated(true) {
        if let Ok(mut looking) = LOOKING.lock() {
            *looking = Some(Looking {
                _controller: controller,
                _delegate: delegate,
            });
        }
        Ok(())
    } else {
        share_file(path)
    }
}
