//! Keyboard access to the system Passwords AutoFill panel. macOS owns the
//! credential picker and inserts the chosen value itself: this app never reads,
//! stores or forwards the selected secret.
//!
//! One shortcut press starts a short chain: after the panel inserts a value, the
//! next empty field of the same form is focused and the panel opens again, until
//! the form has no empty field left. The page script only moves focus.
//!
//! The panel action and the AppKit AutoFill controller are not public API. Every
//! private selector is checked at runtime; if one disappears, the feature falls
//! back to the public context menu at the cursor (macOS 15+) without chaining.
use std::{
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use objc2::{
    msg_send,
    runtime::{AnyClass, AnyObject, Imp, Sel},
    sel,
};
use objc2_app_kit::NSApplication;
use objc2_foundation::MainThreadMarker;
use tauri::{
    menu::{MenuItem, MenuItemKind, PredefinedMenuItem, Submenu},
    AppHandle, Manager, WebviewWindow,
};

pub const MENU_ID: &str = "autofill-passwords";
const ACCELERATOR: &str = "CmdOrCtrl+Alt+P";
/// A chain step is ignored if the panel was opened longer ago than this.
const CHAIN_TIMEOUT: Duration = Duration::from_secs(90);
/// Lets WebKit apply the inserted text before the next field is chosen.
const INSERT_SETTLE: Duration = Duration::from_millis(250);
/// Lets AppKit pick up the newly focused field before the panel reopens.
const FOCUS_SETTLE: Duration = Duration::from_millis(300);

/// Focuses the next empty, visible, editable text field after the focused one
/// in its form (or document). Returns "next", "done" or "none". Values are only
/// tested for emptiness, never read out.
const FOCUS_NEXT_JS: &str = r#"(function () {
  var active = document.activeElement;
  while (active && active.tagName === 'IFRAME') {
    try { active = active.contentDocument.activeElement; } catch (_) { break; }
  }
  if (!active || active.tagName !== 'INPUT') return 'none';
  var types = ['', 'text', 'email', 'tel', 'password', 'number', 'search'];
  function fillable(input) {
    if (types.indexOf((input.getAttribute('type') || '').toLowerCase()) < 0) return false;
    if (input.disabled || input.readOnly || !input.getClientRects().length) return false;
    var style = input.ownerDocument.defaultView.getComputedStyle(input);
    return style.visibility !== 'hidden' && style.display !== 'none';
  }
  var scope = active.form || active.ownerDocument;
  var inputs = Array.prototype.filter.call(scope.querySelectorAll('input'), fillable);
  for (var i = inputs.indexOf(active) + 1; i > 0 && i < inputs.length; i++) {
    if (!inputs[i].value) { inputs[i].focus(); return 'next'; }
  }
  return 'done';
})()"#;

static APP: OnceLock<AppHandle> = OnceLock::new();
/// Window label and start time of the active chain.
static CHAIN: Mutex<Option<(String, Instant)>> = Mutex::new(None);
static ORIGINAL_PERFORM: OnceLock<Imp> = OnceLock::new();

type PerformTextOperations =
    unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, *mut AnyObject);

fn autofill_controller() -> Option<&'static AnyClass> {
    AnyClass::get(c"NSAutoFillHeuristicController")
}

/// Adds "AutoFill Password…" to the Edit menu (created if missing) and observes
/// AutoFill insertions so the chain can continue.
pub fn install(app: &AppHandle) -> tauri::Result<()> {
    let _ = APP.set(app.clone());
    observe_insertions();
    let Some(root) = app.menu() else {
        return Ok(());
    };
    let mut edit = None;
    for item in root.items()? {
        if let MenuItemKind::Submenu(submenu) = item {
            if submenu.text()? == "Edit" {
                edit = Some(submenu);
                break;
            }
        }
    }
    let edit = match edit {
        Some(edit) => edit,
        None => {
            let edit = Submenu::with_id(app, "teams-edit", "Edit", true)?;
            root.insert(&edit, 1)?;
            edit
        }
    };
    edit.append_items(&[
        &PredefinedMenuItem::separator(app)?,
        &MenuItem::with_id(app, MENU_ID, "AutoFill Password…", true, Some(ACCELERATOR))?,
    ])
}

/// Menu handler: starts a chain on the focused window and opens the panel.
pub fn show(app: &AppHandle) {
    let window = app
        .webview_windows()
        .into_values()
        .find(|window| window.is_focused().unwrap_or(false));
    if let Ok(mut chain) = CHAIN.lock() {
        *chain = window.map(|window| (window.label().to_owned(), Instant::now()));
    }
    open_panel();
}

/// Opens the Passwords panel for the focused field of the key window.
fn open_panel() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    refresh_focused_field(&app);
    for action in [sel!(_handleInsertFromPasswordsCommand:), sel!(showContextMenuForSelection:)] {
        let handled: bool = unsafe {
            msg_send![&*app, sendAction: action, to: None::<&AnyObject>, from: None::<&AnyObject>]
        };
        if handled {
            return;
        }
    }
    eprintln!("[msteams] Passwords AutoFill is unavailable for the focused view");
}

/// A web view stays the native first responder while the page moves focus
/// between its fields, so AppKit can keep the previous field's AutoFill state.
/// Opening the panel with that state breaks its search: ask AppKit to re-read
/// the focused field first, as it does when a view becomes first responder.
fn refresh_focused_field(app: &NSApplication) {
    let Some(class) = autofill_controller() else {
        return;
    };
    let update_traits = sel!(_updateDocumentTraitsForView:);
    let update_state = sel!(_updateDocumentStateForView:);
    if !class.responds_to(update_traits) || !class.responds_to(update_state) {
        return;
    }
    unsafe {
        let shared: *mut AnyObject = msg_send![class, sharedInstance];
        let window: *mut AnyObject = msg_send![app, keyWindow];
        if shared.is_null() || window.is_null() {
            return;
        }
        let responder: *mut AnyObject = msg_send![window, firstResponder];
        let view_class = AnyClass::get(c"NSView");
        let is_view: bool = match (responder.is_null(), view_class) {
            (false, Some(view_class)) => msg_send![responder, isKindOfClass: view_class],
            _ => false,
        };
        if is_view {
            let _: () = msg_send![shared, _updateDocumentTraitsForView: responder];
            let _: () = msg_send![shared, _updateDocumentStateForView: responder];
        }
    }
}

/// Wraps the AppKit method that receives the value chosen in the panel. The
/// value is passed through untouched; only "an AutoFill insertion happened" is
/// used, to schedule the next chain step.
fn observe_insertions() {
    let Some(class) = autofill_controller() else {
        return;
    };
    let Some(method) = class.instance_method(sel!(performTextOperations:resultHandler:)) else {
        return;
    };
    let signature_matches = method.return_type().to_bytes() == b"v"
        && method.arguments_count() == 4
        && method.argument_type(2).is_some_and(|t| t.to_bytes() == b"@")
        && method.argument_type(3).is_some_and(|t| t.to_bytes() == b"@?");
    if !signature_matches || ORIGINAL_PERFORM.get().is_some() {
        return;
    }
    let replacement: PerformTextOperations = perform_text_operations;
    let original = unsafe { method.set_implementation(std::mem::transmute::<PerformTextOperations, Imp>(replacement)) };
    let _ = ORIGINAL_PERFORM.set(original);
}

unsafe extern "C-unwind" fn perform_text_operations(
    this: *mut AnyObject,
    cmd: Sel,
    operations: *mut AnyObject,
    handler: *mut AnyObject,
) {
    if let Some(original) = ORIGINAL_PERFORM.get() {
        let original = std::mem::transmute::<Imp, PerformTextOperations>(*original);
        original(this, cmd, operations, handler);
    }
    if is_autofill_insertion(operations) {
        schedule_next_field();
    }
}

fn is_autofill_insertion(operations: *mut AnyObject) -> bool {
    let selector = sel!(isAutoFillTextOperation);
    if operations.is_null() {
        return false;
    }
    unsafe {
        let responds: bool = msg_send![operations, respondsToSelector: selector];
        responds && msg_send![operations, isAutoFillTextOperation]
    }
}

fn active_chain_window() -> Option<String> {
    let chain = CHAIN.lock().ok()?;
    let (label, started) = chain.as_ref()?;
    (started.elapsed() < CHAIN_TIMEOUT).then(|| label.clone())
}

fn end_chain() {
    if let Ok(mut chain) = CHAIN.lock() {
        *chain = None;
    }
}

fn after(delay: Duration, task: impl FnOnce(&AppHandle) + Send + 'static) {
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        if let Some(app) = APP.get() {
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || task(&handle));
        }
    });
}

fn schedule_next_field() {
    let Some(label) = active_chain_window() else {
        return;
    };
    after(INSERT_SETTLE, move |app| {
        let Some(window) = app.get_webview_window(&label) else {
            return end_chain();
        };
        if !window.is_focused().unwrap_or(false) {
            return end_chain();
        }
        focus_next_field(window, label);
    });
}

fn focus_next_field(window: WebviewWindow, label: String) {
    let evaluated = window.eval_with_callback(FOCUS_NEXT_JS, move |result| {
        if result.trim() != "\"next\"" {
            return end_chain();
        }
        if let Ok(mut chain) = CHAIN.lock() {
            *chain = Some((label.clone(), Instant::now()));
        }
        let label = label.clone();
        after(FOCUS_SETTLE, move |app| {
            let focused = app
                .get_webview_window(&label)
                .is_some_and(|window| window.is_focused().unwrap_or(false));
            if focused && active_chain_window().as_deref() == Some(label.as_str()) {
                open_panel();
            } else {
                end_chain();
            }
        });
    });
    if evaluated.is_err() {
        end_chain();
    }
}
