//! Makes a ringing Teams call visible outside the window: a native notification
//! with sound, a Dock icon that bounces until the user reacts, and the main
//! window ordered in front of other apps without taking keyboard focus. All of
//! it is withdrawn when the ringing ends (answered, declined or missed).
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::Duration,
};

use objc2::{msg_send, runtime::AnyObject};
use objc2_app_kit::{NSApplication, NSRequestUserAttentionType};
use objc2_foundation::MainThreadMarker;
use tauri::{AppHandle, Manager};

/// Fixed identifier: a new ring replaces the previous call notification.
const NOTIFICATION_ID: &str = "incoming-call";
pub const MAX_CALLER: usize = 256;

/// Dock attention request to cancel when the ringing ends.
static ATTENTION: Mutex<Option<isize>> = Mutex::new(None);
/// Window level to restore when the ringing ends; set while the window floats.
static RAISED_LEVEL: Mutex<Option<isize>> = Mutex::new(None);
/// `NSFloatingWindowLevel`: above normal windows of every app.
const FLOATING_LEVEL: isize = 3;
/// Safety net: Teams stops ringing well before this. If its "ended" signal is
/// lost (reload, client change), the window must not stay floating forever.
const RING_TIMEOUT: Duration = Duration::from_secs(90);
/// Incremented by every ringing and ended event; a timeout only applies to the
/// ring that scheduled it.
static RING_GENERATION: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, PartialEq, Eq)]
pub enum CallState {
    Ringing(Option<String>),
    Ended,
}

impl CallState {
    /// Validates the page message. The caller is a display name only, bounded
    /// and stripped of control characters; it is never logged.
    pub fn parse(state: &str, caller: Option<String>) -> Option<Self> {
        match state {
            "ringing" => Some(Self::Ringing(
                caller
                    .map(|caller| {
                        caller
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(MAX_CALLER)
                            .collect::<String>()
                            .trim()
                            .to_owned()
                    })
                    .filter(|caller| !caller.is_empty()),
            )),
            "ended" => Some(Self::Ended),
            _ => None,
        }
    }
}

/// Notification title and body for a ringing call.
pub fn notification_text(caller: Option<&str>) -> (String, String) {
    match caller {
        Some(caller) => (caller.to_owned(), "Incoming Teams call".to_owned()),
        None => ("Incoming call".to_owned(), "Someone is calling you in Teams".to_owned()),
    }
}

pub async fn apply(app: &AppHandle, state: CallState) {
    match state {
        CallState::Ringing(caller) => {
            let generation = RING_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
            let expiry = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(RING_TIMEOUT);
                if RING_GENERATION.load(Ordering::SeqCst) == generation {
                    tauri::async_runtime::block_on(apply(&expiry, CallState::Ended));
                }
            });
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                bring_forward(&handle);
                request_attention();
            });
            let (title, body) = notification_text(caller.as_deref());
            // A denied notification permission must not block the other alerts.
            let _ = tauri::async_runtime::spawn_blocking(move || {
                super::native_notifications::show(NOTIFICATION_ID, &title, &body, false)
            })
            .await;
        }
        CallState::Ended => {
            RING_GENERATION.fetch_add(1, Ordering::SeqCst);
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                cancel_attention();
                restore_level(&handle);
            });
            let _ = tauri::async_runtime::spawn_blocking(|| {
                super::native_notifications::close(NOTIFICATION_ID)
            })
            .await;
        }
    }
}

/// Shows the main window (also when hidden to the tray) floating above other
/// apps' windows while the call rings. It does not activate the app, so typing
/// elsewhere is not captured; the normal level returns when the ringing ends.
fn bring_forward(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    // `show()` would make the window key (makeKeyAndOrderFront) and register the
    // app as frontmost; orderFrontRegardless below also shows a hidden window.
    if window.is_minimized().unwrap_or(false) {
        let _ = window.unminimize();
    }
    if let Ok(ns_window) = window.ns_window() {
        let ns_window = ns_window.cast::<AnyObject>();
        if !ns_window.is_null() {
            // SAFETY: Tauri returns the live NSWindow of this window on the main thread.
            unsafe {
                if let Ok(mut raised) = RAISED_LEVEL.lock() {
                    if raised.is_none() {
                        let level: isize = msg_send![ns_window, level];
                        if level < FLOATING_LEVEL {
                            *raised = Some(level);
                            let _: () = msg_send![ns_window, setLevel: FLOATING_LEVEL];
                        }
                    }
                }
                let _: () = msg_send![ns_window, orderFrontRegardless];
            }
        }
    }
}

/// Bounces the Dock icon until the app is activated or the ringing ends.
/// macOS ignores the request (returns 0) when the app is already active.
fn request_attention() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let request = app.requestUserAttention(NSRequestUserAttentionType::CriticalRequest);
    if let Ok(mut attention) = ATTENTION.lock() {
        if let Some(previous) = attention.replace(request) {
            if previous != 0 && previous != request {
                app.cancelUserAttentionRequest(previous);
            }
        }
    }
}

fn restore_level(app: &AppHandle) {
    let Some(level) = RAISED_LEVEL.lock().ok().and_then(|mut raised| raised.take()) else {
        return;
    };
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    if let Ok(ns_window) = window.ns_window() {
        let ns_window = ns_window.cast::<AnyObject>();
        if !ns_window.is_null() {
            // SAFETY: Tauri returns the live NSWindow of this window on the main thread.
            unsafe {
                let _: () = msg_send![ns_window, setLevel: level];
            }
        }
    }
}

fn cancel_attention() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    if let Some(request) = ATTENTION.lock().ok().and_then(|mut attention| attention.take()) {
        if request != 0 {
            NSApplication::sharedApplication(mtm).cancelUserAttentionRequest(request);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_states_are_accepted() {
        assert_eq!(CallState::parse("ended", Some("ignored".into())), Some(CallState::Ended));
        assert_eq!(CallState::parse("ringing", None), Some(CallState::Ringing(None)));
        assert_eq!(CallState::parse("connected", None), None);
        assert_eq!(CallState::parse("", None), None);
    }

    #[test]
    fn caller_is_trimmed_bounded_and_free_of_control_characters() {
        assert_eq!(
            CallState::parse("ringing", Some("  Jane\u{7}\nDoe  ".into())),
            Some(CallState::Ringing(Some("JaneDoe".into())))
        );
        assert_eq!(CallState::parse("ringing", Some(" \n ".into())), Some(CallState::Ringing(None)));
        let long = "é".repeat(MAX_CALLER + 10);
        let Some(CallState::Ringing(Some(caller))) = CallState::parse("ringing", Some(long)) else {
            panic!("expected a caller");
        };
        assert_eq!(caller.chars().count(), MAX_CALLER);
    }

    #[test]
    fn notification_names_the_caller_when_known() {
        assert_eq!(
            notification_text(Some("Jane Doe")),
            ("Jane Doe".into(), "Incoming Teams call".into())
        );
        assert_eq!(notification_text(None).0, "Incoming call");
    }
}
