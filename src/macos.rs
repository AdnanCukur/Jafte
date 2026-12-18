//! macOS glue: the menu bar, and files opened from Finder or the Dock.
//!
//! Both deliver into static queues that `JafteApp` drains every frame, so the
//! app itself has no platform code and the headless tests never touch AppKit.

use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::{Mutex, OnceLock};

use block2::RcBlock;
use muda::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{sel, MainThreadMarker};
use objc2_app_kit::{NSApplication, NSApplicationWillFinishLaunchingNotification};
use objc2_foundation::{NSArray, NSNotification, NSNotificationCenter, NSURL};

/// A menu item the user picked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuCommand {
    New,
    Open,
    Save,
    SaveAs,
    /// Close the active tab (the window when there are none).
    Close,
    NextTab,
    PrevTab,
    Quit,
}

static COMMANDS: Mutex<Vec<MenuCommand>> = Mutex::new(Vec::new());
static OPENED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static CTX: OnceLock<egui::Context> = OnceLock::new();

/// Menu picks since the last call.
pub fn take_commands() -> Vec<MenuCommand> {
    std::mem::take(&mut *COMMANDS.lock().unwrap())
}

/// Files macOS asked us to open (Finder, Dock, Open With) since the last call.
pub fn take_opened() -> Vec<PathBuf> {
    std::mem::take(&mut *OPENED.lock().unwrap())
}

fn wake() {
    if let Some(ctx) = CTX.get() {
        ctx.request_repaint();
    }
}

/// Call before the event loop runs (from eframe's `event_loop_builder`), so
/// a file that launched the app is caught too.
pub fn install_open_handler() {
    // AppKit only asks the app delegate about files once launching has
    // started, and winit's delegate doesn't answer. When launching starts,
    // teach that delegate `application:openURLs:`.
    let block = RcBlock::new(|_: NonNull<NSNotification>| add_open_urls_to_delegate());
    let center = NSNotificationCenter::defaultCenter();
    // SAFETY: the block only touches AppKit on the main thread, where
    // notifications posted by NSApplication are delivered.
    let observer = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(NSApplicationWillFinishLaunchingNotification),
            None,
            None,
            &block,
        )
    };
    std::mem::forget(observer);
}

fn add_open_urls_to_delegate() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    let Some(delegate) = app.delegate() else { return };
    let obj: &AnyObject = delegate.as_ref();
    let cls: *const AnyClass = obj.class();
    type OpenUrls = unsafe extern "C-unwind" fn(&AnyObject, Sel, &AnyObject, &NSArray<NSURL>);
    let f: OpenUrls = open_urls;
    // SAFETY: the method's type encoding ("v@:@@": void, self, _cmd, app,
    // urls) matches `open_urls`; adding a method that doesn't exist yet is
    // allowed at any time.
    unsafe {
        let imp: Imp = std::mem::transmute::<OpenUrls, Imp>(f);
        objc2::ffi::class_addMethod(
            cls as *mut AnyClass,
            sel!(application:openURLs:),
            imp,
            c"v@:@@".as_ptr(),
        );
    }
}

unsafe extern "C-unwind" fn open_urls(_: &AnyObject, _: Sel, _: &AnyObject, urls: &NSArray<NSURL>) {
    let paths: Vec<PathBuf> = urls.iter().filter_map(|u| u.to_file_path()).collect();
    OPENED.lock().unwrap().extend(paths);
    wake();
}

/// Builds the menu bar: jafte, File, Window. Call once, on the main thread,
/// after the app has launched (e.g. from the eframe app creator).
pub fn install_menu(ctx: &egui::Context) {
    let _ = CTX.set(ctx.clone());
    let item = |id: &str, text: &str, keys: &str| {
        MenuItem::with_id(id, text, true, Some(keys.parse().expect("accelerator")))
    };
    let sep = PredefinedMenuItem::separator;

    let app_menu = Submenu::new("jafte", true);
    let file = Submenu::new("File", true);
    let window = Submenu::new("Window", true);
    let built = (|| -> muda::Result<Menu> {
        app_menu.append_items(&[
            &PredefinedMenuItem::about(Some("About jafte"), None),
            &sep(),
            &PredefinedMenuItem::services(None),
            &sep(),
            &PredefinedMenuItem::hide(None),
            &PredefinedMenuItem::hide_others(None),
            &PredefinedMenuItem::show_all(None),
            &sep(),
            // Not the predefined Quit: it ends the process via `terminate:`,
            // skipping the unsaved-changes prompt.
            &item("quit", "Quit jafte", "CmdOrCtrl+Q"),
        ])?;
        file.append_items(&[
            &item("new", "New", "CmdOrCtrl+N"),
            &item("open", "Open…", "CmdOrCtrl+O"),
            &sep(),
            &item("save", "Save", "CmdOrCtrl+S"),
            &item("save_as", "Save As…", "CmdOrCtrl+Shift+S"),
            &sep(),
            &item("close", "Close Tab", "CmdOrCtrl+W"),
        ])?;
        window.append_items(&[
            &item("next_tab", "Show Next Tab", "CmdOrCtrl+Shift+BracketRight"),
            &item("prev_tab", "Show Previous Tab", "CmdOrCtrl+Shift+BracketLeft"),
            &sep(),
            &PredefinedMenuItem::minimize(None),
            &PredefinedMenuItem::zoom(None),
            &sep(),
            &PredefinedMenuItem::fullscreen(None),
        ])?;
        Menu::with_items(&[&app_menu, &file, &window])
    })();
    let Ok(menu) = built else { return };
    menu.init_for_nsapp();
    window.set_as_windows_menu_for_nsapp();
    // The menu must outlive the app; it lives as long as the process anyway.
    std::mem::forget(menu);

    MenuEvent::set_event_handler(Some(|e: MenuEvent| {
        let cmd = match e.id().as_ref() {
            "new" => MenuCommand::New,
            "open" => MenuCommand::Open,
            "save" => MenuCommand::Save,
            "save_as" => MenuCommand::SaveAs,
            "close" => MenuCommand::Close,
            "next_tab" => MenuCommand::NextTab,
            "prev_tab" => MenuCommand::PrevTab,
            "quit" => MenuCommand::Quit,
            _ => return,
        };
        COMMANDS.lock().unwrap().push(cmd);
        wake();
    }));
}
