//! Native Win32 system tray, on winsafe.
//!
//! Two things here are load-bearing and not obvious from the code:
//!
//! - `TaskbarCreated` is handled, so the icon comes back when Explorer
//!   restarts. Without it the icon is gone for the rest of the session.
//! - `NOTIFYICON_VERSION_4` is requested, which is what makes the shell report
//!   keyboard invocation of the icon as `WM_CONTEXTMENU` with a usable
//!   position. Without it, reaching the menu from the keyboard is unreliable.
//!   It also suppresses the standard tooltip, which is why `NIF_SHOWTIP` is set
//!   on every notification - a screen reader reads the icon's name from it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use winsafe::prelude::*;
use winsafe::{self as w, co, gui, msg};

use crate::config::BotConfig;
use crate::gui_native::manager::{BotManager, BotStatus};
use crate::gui_native::facts::FactsCache;
use crate::gui_native::menu::{BotAction, MenuAction, MenuBuilder, MenuEntry, MenuFacts};
use crate::gui_native::tooltip::build_tooltip;
use super::resource_ids::IDI_TRAY;

/// Our icon's id within this window. Any constant works; it only has to be
/// stable between the add, the updates and the delete.
const TRAY_ICON_ID: u32 = 1;

/// Private message the shell sends us about the icon.
const WM_TRAY_CALLBACK: u32 = 0x8000 + 1; // WM_APP + 1

/// Timer that drains bot status updates.
const TIMER_STATUS: usize = 1;
const TIMER_STATUS_MS: u32 = 200;

/// Shell notifications we act on, absent from winsafe's constants.
const NIN_SELECT: u16 = 0x0400; // WM_USER + 0
const NIN_KEYSELECT: u16 = 0x0401; // WM_USER + 1

/// Ask the shell for the modern callback contract.
const NOTIFYICON_VERSION_4: u32 = 4;

/// Everything the event closures share.
struct Tray {
    manager: Rc<RefCell<BotManager>>,
    menus: RefCell<MenuBuilder>,
    /// Spotify/YouTube state for the menu, read from disk at most occasionally.
    facts: RefCell<FactsCache>,
    status_rx: crossbeam_channel::Receiver<(String, BotStatus)>,
    /// Outcome of a Spotify sign-in started from the menu. Reported on the
    /// message loop, because a worker thread must not touch the UI.
    auth_rx: crossbeam_channel::Receiver<Result<(), String>>,
    auth_tx: crossbeam_channel::Sender<Result<(), String>>,
    /// Kept alive for as long as the icon refers to it.
    icon: w::guard::DestroyIconGuard,
    /// Result of the startup update check, when one was started.
    update_rx: Option<crossbeam_channel::Receiver<Option<crate::update::UpdateInfo>>>,
    /// The startup update result is acted on once.
    update_done: Cell<bool>,
    /// Set once shutdown begins, so a dialog dismissed during exit cannot
    /// start bots into a closing app.
    exiting: Cell<bool>,
    /// Whether an update left only the old YouTube tools, worked out off the
    /// message loop. The offer is made once.
    tools_offer_rx: crossbeam_channel::Receiver<bool>,
    tools_offer_done: Cell<bool>,
}

/// Run the tray. Blocks until the user exits.
pub fn run() {
    // Sort a legacy flat data folder before anything reads from it; the report
    // is logged once logging exists, just below.
    let layout_migration = crate::paths::migrate_data_layout();
    let log_dir = crate::paths::logs_dir();
    let _log_guard = crate::logging::init_file_logging(&log_dir, "tray");
    crate::paths::log_migration(&layout_migration);
    // Catch up with whatever this build expects but the disk has not got yet.
    // The tray relaunches itself after an update, so this is the new binary's
    // first run either way; it is also what covers an exe replaced by hand.
    // Never prompts: nothing may block the message loop before it exists.
    crate::postupdate::reconcile(crate::postupdate::Mode::Startup);

    let wnd = gui::WindowMain::new(gui::WindowMainOpts {
        title: "TT Spotify",
        // Never shown. TOOLWINDOW keeps it out of the taskbar and Alt-Tab; a
        // plain hidden window would still appear there. It must be a real
        // top-level window rather than a message-only one, because
        // TaskbarCreated is broadcast and message-only windows do not receive
        // broadcasts.
        ex_style: co::WS_EX::TOOLWINDOW,
        style: co::WS::OVERLAPPED,
        size: (0, 0),
        ..Default::default()
    });

    let hinst = w::HINSTANCE::GetModuleHandle(None).expect("module handle");
    let icon = match hinst.LoadIcon(w::IdIdiStr::Id(IDI_TRAY)) {
        Ok(i) => i,
        Err(e) => {
            // Losing the icon should not stop the bots running, so fall back to
            // the stock application icon rather than giving up.
            tracing::error!("Could not load the tray icon resource: {e}; using the stock icon");
            w::HINSTANCE::NULL
                .LoadIcon(w::IdIdiStr::Idi(co::IDI::APPLICATION))
                .expect("stock icon")
        }
    };

    let (status_tx, status_rx) = crossbeam_channel::unbounded::<(String, BotStatus)>();
    let (auth_tx, auth_rx) = crossbeam_channel::unbounded::<Result<(), String>>();
    let manager = Rc::new(RefCell::new(BotManager::new(status_tx)));

    // Only gate startup on an update check when there is something to gate:
    // a fresh install has no bots to delay, so it goes straight to the
    // "create a config?" prompt with no network wait.
    // Ask a Deno on PATH its version now, off the message loop, so the first
    // menu does not launch it there. The answer is remembered per binary.
    // The same check also says whether to offer the new YouTube tools.
    let (tools_tx, tools_offer_rx) = crossbeam_channel::bounded::<bool>(1);
    std::thread::spawn(move || {
        let _ = tools_tx.send(crate::gui_native::youtube_tools::offer_after_upgrade());
    });

    let has_configs = !crate::config::list_configs().is_empty();
    let update_rx = if has_configs && crate::settings::load().check_updates_on_startup {
        let (tx, rx) = crossbeam_channel::unbounded();
        std::thread::spawn(move || {
            let _ = tx.send(check_for_update());
        });
        Some(rx)
    } else {
        None
    };

    let tray = Rc::new(Tray {
        manager,
        menus: RefCell::new(MenuBuilder::new()),
        facts: RefCell::new(FactsCache::new()),
        status_rx,
        auth_rx,
        auth_tx,
        icon,
        update_rx,
        update_done: Cell::new(false),
        exiting: Cell::new(false),
        tools_offer_rx,
        tools_offer_done: Cell::new(false),
    });

    {
        // The updater replaces the exe and relaunches with process::exit, which
        // skips wm_destroy, so the bots have to be stopped explicitly first —
        // and the tray icon removed, or it lingers as a ghost with the same
        // name next to the new instance's icon (a broken duplicate for anyone
        // tabbing through the notification area with a screen reader).
        let manager = tray.manager.clone();
        let wnd_for_hook = wnd.clone();
        crate::gui_native::update_dialog::set_prepare_relaunch(move || {
            remove_icon(wnd_for_hook.hwnd());
            manager
                .borrow_mut()
                .stop_all_with_timeout(std::time::Duration::from_secs(3));
        });
    }

    // TaskbarCreated is broadcast when Explorer restarts; without re-adding the
    // icon it is gone for the rest of the session.
    let taskbar_created = w::RegisterWindowMessage("TaskbarCreated").unwrap_or(0);

    register_events(&wnd, &tray, taskbar_created);

    if let Err(e) = wnd.run_main(Some(co::SW::HIDE)) {
        tracing::error!("Tray message loop ended with an error: {e}");
    }
}

/// Wire up every window message the tray reacts to. Must happen before the
/// window is created, which is why it is separate from `run`.
fn register_events(wnd: &gui::WindowMain, tray: &Rc<Tray>, taskbar_created: u32) {
    // --- Created: show the icon, start the status timer, start the bots ---
    {
        let tray = tray.clone();
        let wnd2 = wnd.clone();
        wnd.on().wm_create(move |_| {
            add_icon(wnd2.hwnd(), &tray.icon);
            update_tooltip(wnd2.hwnd(), &tray);
            let _ = wnd2.hwnd().SetTimer(TIMER_STATUS, TIMER_STATUS_MS, None);
            // Bots start immediately; the update check runs alongside them.
            // Gating startup on the check cost every launch the whole GitHub
            // round trip (measured 2.5 s cold, 8 s worst case) to cover the
            // rare day an update exists — and accepting one stops all bots
            // through the relaunch hook anyway.
            start_bots(&wnd2, &tray);
            Ok(0)
        });
    }

    // --- The shell talking to us about the icon ---
    {
        let tray = tray.clone();
        let wnd2 = wnd.clone();
        wnd.on().wm(unsafe { co::WM::from_raw(WM_TRAY_CALLBACK) }, move |p: msg::Wm| {
            // Under version 4 the low word of lParam is the notification and
            // wParam carries the screen position the shell wants a menu at.
            // Taking the position from the shell rather than the cursor is what
            // makes keyboard invocation land in the right place.
            let notification = (p.lparam as u32 & 0xffff) as u16;
            let x = (p.wparam & 0xffff) as i16 as i32;
            let y = ((p.wparam >> 16) & 0xffff) as i16 as i32;
            const WM_CONTEXTMENU: u16 = 0x007b;
            match notification {
                WM_CONTEXTMENU | NIN_SELECT | NIN_KEYSELECT => {
                    // Left click and Enter both open the menu: with no main
                    // window to show, there is no more useful primary action,
                    // and a dead click reads as a broken icon.
                    show_menu(wnd2.hwnd(), &wnd2, &tray, w::POINT::with(x, y));
                }
                _ => {}
            }
            Ok(0)
        });
    }

    // --- Explorer restarted: put the icon back ---
    if taskbar_created != 0 {
        let tray = tray.clone();
        let wnd2 = wnd.clone();
        wnd.on()
            .wm(unsafe { co::WM::from_raw(taskbar_created) }, move |_| {
                tracing::info!("Explorer restarted; restoring the tray icon");
                add_icon(wnd2.hwnd(), &tray.icon);
                update_tooltip(wnd2.hwnd(), &tray);
                Ok(0)
            });
    }

    // --- Status updates and the one-shot startup update result ---
    {
        let tray = tray.clone();
        let wnd2 = wnd.clone();
        wnd.on().wm_timer(TIMER_STATUS, move || {
            let mut changed = false;
            while tray.status_rx.try_recv().is_ok() {
                changed = true;
            }
            if changed {
                update_tooltip(wnd2.hwnd(), &tray);
            }
            // These two can open dialogs; hold them back while a menu action
            // (possibly its own modal) is running — the next tick retries.
            if let Some(_guard) = ModalGuard::acquire() {
                poll_startup_update(&wnd2, &tray);
                report_auth_outcome(wnd2.hwnd(), &tray);
                poll_tools_offer(&wnd2, &tray);
            }
            Ok(())
        });
    }

    // --- Exit: take the icon down and let the bots disconnect cleanly ---
    {
        let tray = tray.clone();
        let wnd2 = wnd.clone();
        wnd.on().wm_destroy(move || {
            tray.exiting.set(true);
            let _ = wnd2.hwnd().KillTimer(TIMER_STATUS);
            remove_icon(wnd2.hwnd());
            // Bounded: a bot with a live session sees the flag within one poll
            // and leaves the server tidily, but exit must never hang on one
            // that does not.
            tray.manager
                .borrow_mut()
                .stop_all_with_timeout(std::time::Duration::from_secs(3));
            w::PostQuitMessage(0);
            Ok(())
        });
    }

    // --- Logoff / shutdown / restart: Windows sends WM_ENDSESSION and then
    // terminates the process without a WM_DESTROY, so without this handler no
    // bot ever disconnected and the server kept a ghost user per bot until it
    // timed out — colliding with the same account's re-login on autostart. ---
    {
        let tray = tray.clone();
        let wnd2 = wnd.clone();
        wnd.on().wm(co::WM::ENDSESSION, move |p: msg::Wm| {
            // wParam FALSE means an earlier WM_QUERYENDSESSION round was
            // aborted and the session is not ending after all.
            if p.wparam == 0 || tray.exiting.get() {
                return Ok(0);
            }
            tray.exiting.set(true);
            let _ = wnd2.hwnd().KillTimer(TIMER_STATUS);
            remove_icon(wnd2.hwnd());
            // Bounded, exactly like the menu Exit path: Windows allows only a
            // short grace period after WM_ENDSESSION before killing the
            // process regardless, so this must never block indefinitely.
            tray.manager
                .borrow_mut()
                .stop_all_with_timeout(std::time::Duration::from_secs(3));
            Ok(0)
        });
    }
}

/// Base icon data. `uFlags` is set by each caller for what it is changing.
fn icon_data(hwnd: &w::HWND) -> w::NOTIFYICONDATA {
    let mut nid = w::NOTIFYICONDATA::default();
    nid.hWnd = unsafe { hwnd.raw_copy() };
    nid.uID = TRAY_ICON_ID;
    nid
}

fn add_icon(hwnd: &w::HWND, icon: &w::guard::DestroyIconGuard) {
    let mut nid = icon_data(hwnd);
    // SHOWTIP is required, not optional: asking for NOTIFYICON_VERSION_4
    // below suppresses the standard tooltip unless it is set, and a screen
    // reader takes the icon's accessible name from that tooltip. Without it
    // the icon reads as a bare "TT Spotify" with no status.
    nid.uFlags = co::NIF::ICON | co::NIF::MESSAGE | co::NIF::TIP | co::NIF::SHOWTIP;
    nid.uCallbackMessage = unsafe { co::WM::from_raw(WM_TRAY_CALLBACK) };
    nid.hIcon = unsafe { icon.raw_copy() };
    nid.set_szTip("TT Spotify");
    if let Err(e) = w::Shell_NotifyIcon(co::NIM::ADD, &nid) {
        tracing::error!("Could not add the tray icon: {e}");
        return;
    }
    // Opt into the modern callback contract. Only meaningful after ADD.
    let mut ver = icon_data(hwnd);
    ver.uVersion = NOTIFYICON_VERSION_4;
    if let Err(e) = w::Shell_NotifyIcon(co::NIM::SETVERSION, &ver) {
        tracing::warn!("Tray icon is using the legacy callback contract: {e}");
    }
}

fn remove_icon(hwnd: &w::HWND) {
    let nid = icon_data(hwnd);
    if let Err(e) = w::Shell_NotifyIcon(co::NIM::DELETE, &nid) {
        tracing::warn!("Could not remove the tray icon: {e}");
    }
}

/// Push the current bot statuses into the icon's tooltip.
fn update_tooltip(hwnd: &w::HWND, tray: &Tray) {
    let text = build_tooltip(&tray.manager.borrow().statuses());
    let mut nid = icon_data(hwnd);
    // SHOWTIP again: it is a property of the notification, so leaving it off
    // here would re-suppress the tooltip on the first status change.
    nid.uFlags = co::NIF::TIP | co::NIF::SHOWTIP;
    nid.set_szTip(&text);
    if let Err(e) = w::Shell_NotifyIcon(co::NIM::MODIFY, &nid) {
        // Warn, not debug: the tooltip is the only status a tray-only app
        // shows, and the default filter would have hidden a debug line.
        tracing::warn!("Could not update the tray tooltip: {e}");
    }
}

/// Build and show the popup menu, then act on what was chosen.
fn show_menu(hwnd: &w::HWND, wnd: &gui::WindowMain, tray: &Rc<Tray>, at: w::POINT) {
    // One menu action at a time. A modal dialog's message loop still delivers
    // the tray callback, so without this a second menu (and a second config
    // editor over the first, or a second YouTube install racing the same
    // temp paths) was reachable mid-modal.
    let Some(_guard) = ModalGuard::acquire() else {
        // Doing nothing here read as a dead icon while the update window was
        // up. Focus the open window instead, so the icon still leads somewhere.
        focus_open_window(hwnd);
        return;
    };
    let statuses = tray.manager.borrow().statuses();
    let bots: Vec<(String, String, bool)> = statuses
        .iter()
        .map(|(name, status)| {
            let running = tray.manager.borrow().is_running(name);
            (name.clone(), status.to_string(), running)
        })
        .collect();

    // Read from the cache: both of these answers come from disk, and this runs
    // on the message loop every time the menu opens.
    let facts = tray.facts.borrow_mut().get(|| {
        let auth = crate::spotify::auth::SpotifyAuth::new();
        MenuFacts {
        spotify_signed_in: auth.has_cached_credentials(),
        spotify_user: auth.cached_username(),
        youtube_installed: crate::youtube::setup::resolve_paths()
            .map(|p| crate::youtube::setup::is_installed(&p))
            .unwrap_or(false),
        }
    });
    let model = tray.menus.borrow_mut().build(&bots, facts);

    let mut hmenu = match build_hmenu(&model.entries) {
        Ok(m) => m,
        Err(e) => {
            tracing::error!("Could not build the tray menu: {e}");
            return;
        }
    };

    // Required, and easy to miss: without it the menu stays up when the user
    // clicks elsewhere, because the menu's owner is not the foreground window.
    hwnd.SetForegroundWindow();

    let picked = hmenu.TrackPopupMenu(
        co::TPM::RETURNCMD | co::TPM::RIGHTBUTTON,
        at,
        hwnd,
    );
    let _ = hmenu.DestroyMenu();

    match picked {
        Ok(Some(id)) => {
            if let Some(action) = model.action(id as u16) {
                handle_action(hwnd, wnd, tray, action.clone());
            }
        }
        Ok(None) => {} // dismissed
        Err(e) => tracing::error!("Could not show the tray menu: {e}"),
    }
    // The refresh keeps the tooltip current after Start/Stop/Restart (the
    // status timer only fires on messages, and stop_nonblocking sends none) —
    // but Exit has already run WM_DESTROY synchronously inside handle_action,
    // so the icon is deleted and a refresh would warn on every clean exit.
    if !tray.exiting.get() {
        update_tooltip(hwnd, tray);
    }
}

/// Turn the menu model into a real HMENU. Submenus are attached with MF_POPUP,
/// so destroying the returned menu destroys them too.
fn build_hmenu(entries: &[MenuEntry]) -> w::SysResult<w::HMENU> {
    let menu = w::HMENU::CreatePopupMenu()?;
    for entry in entries {
        match entry {
            MenuEntry::Separator => {
                menu.AppendMenu(co::MF::SEPARATOR, w::IdMenu::None, w::BmpPtrStr::None)?;
            }
            MenuEntry::Item { id, label, enabled } => {
                let flags = if *enabled {
                    co::MF::STRING
                } else {
                    co::MF::STRING | co::MF::GRAYED
                };
                menu.AppendMenu(flags, w::IdMenu::Id(*id), w::BmpPtrStr::from_str(label))?;
            }
            MenuEntry::Submenu { label, items } => {
                let sub = build_hmenu(items)?;
                menu.AppendMenu(
                    co::MF::POPUP,
                    w::IdMenu::Menu(&sub),
                    w::BmpPtrStr::from_str(label),
                )?;
            }
        }
    }
    Ok(menu)
}

/// Carry out a chosen menu command.
fn handle_action(
    hwnd: &w::HWND,
    wnd: &gui::WindowMain,
    tray: &Rc<Tray>,
    action: MenuAction,
) {
    match action {
        MenuAction::Exit => {
            let _ = hwnd.DestroyWindow();
        }
        MenuAction::Bot { name, action } => match action {
            BotAction::Start => {
                tray.manager.borrow_mut().start(&name);
            }
            BotAction::Stop => {
                tray.manager.borrow_mut().stop_nonblocking(&name);
            }
            BotAction::Restart => {
                tray.manager.borrow_mut().restart_nonblocking(&name);
            }
            BotAction::Logs => open_logs(hwnd, &name),
            BotAction::Config => edit_config(wnd, tray, &name),
            BotAction::Remove => remove_server(wnd, tray, &name),
        },
        MenuAction::SpotifyAuth => sign_in_spotify(hwnd, wnd, tray),
        MenuAction::CheckUpdates => check_for_updates_now(hwnd, wnd),
        MenuAction::AddServer => add_server(wnd, tray),
        MenuAction::YoutubeInstall => {
            crate::gui_native::progress_dialog::run(wnd, "Install YouTube tools", |p| {
                crate::gui_native::progress_dialog::youtube_install(p)
            });
            // Whether it worked or not, what is on disk may have changed.
            tray.facts.borrow().mark_stale();
        }
        MenuAction::YoutubeUpdate => {
            crate::gui_native::progress_dialog::run(wnd, "Update YouTube tools", |p| {
                crate::gui_native::progress_dialog::youtube_update(p)
            });
            tray.facts.borrow().mark_stale();
        }
        MenuAction::Settings => crate::gui_native::settings_dialog::show(wnd),
        MenuAction::ClearCache => clear_cache(wnd),
    }
}

/// What the confirmation box asks before the cache is emptied.
///
/// Built here rather than inline so the wording can be tested: written across
/// source lines it carried the indentation into the message, which read as a
/// blank gap and a run of spaces mid-sentence.
fn clear_cache_prompt(used: u64) -> String {
    format!(
        "Clear {} of cached music?

This cache is shared by every bot on this computer. The tracks will be downloaded again the next time anyone asks for them.",
        crate::audio_cache::human_size(used)
    )
}

/// Empty the downloaded-audio caches, after saying how much that is.
fn clear_cache(wnd: &gui::WindowMain) {
    let used = crate::audio_cache::size_bytes();
    if used == 0 {
        let _ = wnd.hwnd().MessageBox(
            "There is nothing cached to clear.",
            "Clear cache",
            co::MB::OK | co::MB::ICONINFORMATION,
        );
        return;
    }
    let answer = wnd.hwnd().MessageBox(
        &clear_cache_prompt(used),
        "Clear cache",
        co::MB::YESNO | co::MB::ICONQUESTION,
    );
    if !matches!(answer, Ok(co::DLGID::YES)) {
        return;
    }
    match crate::audio_cache::clear() {
        Ok(freed) => {
            let _ = wnd.hwnd().MessageBox(
                &format!("Freed {}.", crate::audio_cache::human_size(freed)),
                "Clear cache",
                co::MB::OK | co::MB::ICONINFORMATION,
            );
        }
        Err(e) => {
            let _ = wnd.hwnd().MessageBox(
                &format!("{e}"),
                "Clear cache",
                co::MB::OK | co::MB::ICONERROR,
            );
        }
    }
}

/// Create a new config, then start whatever it produced.
fn add_server(wnd: &gui::WindowMain, tray: &Rc<Tray>) {
    let Some(saved) = crate::gui_native::config_dialog::show(wnd, BotConfig::default(), None)
    else {
        return;
    };
    // The dialog allows saving over an existing config after a prompt, but
    // load_configs returns only names it did not already know — so an
    // overwrite used to start nothing, restart nothing, and leave the owning
    // bot running on its old settings with no feedback. Follow edit_config's
    // rule for that case: restart only if running.
    let overwritten = saved
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|name| tray.manager.borrow().config_path(name).is_some())
        .map(str::to_string);
    let names = { tray.manager.borrow_mut().load_configs() };
    let mut m = tray.manager.borrow_mut();
    for name in &names {
        m.start(name);
    }
    if let Some(name) = &overwritten {
        if m.is_running(name) {
            m.restart_nonblocking(name);
        }
    }
    drop(m);
    // A config may have signed in or installed tools.
    tray.facts.borrow().mark_stale();
    update_tooltip(wnd.hwnd(), tray);
}

/// Edit an existing config. A running bot is restarted so the edit takes
/// effect; a stopped one is left stopped.
fn edit_config(wnd: &gui::WindowMain, tray: &Rc<Tray>, name: &str) {
    let Some(path) = tray.manager.borrow().config_path(name) else {
        return;
    };
    let cfg = match BotConfig::load(path.to_str().unwrap_or("")) {
        Ok(c) => c,
        Err(e) => {
            let _ = wnd.hwnd().MessageBox(
                &format!("Could not read {}: {e}", path.display()),
                "TT Spotify",
                co::MB::OK | co::MB::ICONERROR,
            );
            return;
        }
    };
    if crate::gui_native::config_dialog::show(wnd, cfg, Some(path)).is_some() {
        let mut m = tray.manager.borrow_mut();
        if m.is_running(name) {
            m.restart_nonblocking(name);
        }
        drop(m);
        tray.facts.borrow().mark_stale();
        update_tooltip(wnd.hwnd(), tray);
    }
}

/// Delete a bot: stop it, remove its config, then ask about its logs.
///
/// The same set of things the CLI's `remove` deletes, and nothing else — the
/// language choices in `state/` and the Spotify login in `auth/` belong to the
/// whole install, so one bot leaving must not sign the others out.
fn remove_server(wnd: &gui::WindowMain, tray: &Rc<Tray>, name: &str) {
    let Some(path) = tray.manager.borrow().config_path(name) else {
        return;
    };

    let logs = crate::paths::root().join("logs").join(name);
    let Some(choice) =
        crate::gui_native::remove_dialog::show(wnd, name, &path, logs.is_dir())
    else {
        return;
    };

    // Stop before deleting: a running bot writes its volume and modes back to
    // the config, so a bot still alive when the file goes could recreate it.
    tray.manager
        .borrow_mut()
        .forget(name, std::time::Duration::from_secs(5));

    match std::fs::remove_file(&path) {
        Ok(()) => {}
        // Already gone — someone deleted it outside the app. That is the
        // outcome this command wanted, so carry on and finish the job rather
        // than stopping before the logs and the menu are dealt with.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            // The instance is already forgotten, so leaving now would hide the
            // bot from the menu while its config stayed on disk — invisible,
            // unstoppable, and started again the next time any server is
            // added. Put it back and let the user try again.
            tray.manager.borrow_mut().load_configs();
            let _ = wnd.hwnd().MessageBox(
                &format!(
                    "Could not delete {}: {e}\n\nThe bot has been stopped and is still listed.",
                    path.display()
                ),
                "TT Spotify",
                co::MB::OK | co::MB::ICONERROR,
            );
            update_tooltip(wnd.hwnd(), tray);
            return;
        }
    }

    if choice.delete_logs && logs.is_dir() {
        if let Err(e) = std::fs::remove_dir_all(&logs) {
            let _ = wnd.hwnd().MessageBox(
                &format!("Could not delete the logs: {e}"),
                "TT Spotify",
                co::MB::OK | co::MB::ICONERROR,
            );
        }
    }

    tray.facts.borrow().mark_stale();
    update_tooltip(wnd.hwnd(), tray);
}

/// The manual "check for updates". Runs the network call on a worker thread and
/// waits for it without freezing: the message loop keeps running, so the tray
/// stays responsive and its status keeps updating.
fn check_for_updates_now(hwnd: &w::HWND, wnd: &gui::WindowMain) {
    let (tx, rx) = crossbeam_channel::unbounded::<Result<Option<crate::update::UpdateInfo>, String>>();
    std::thread::spawn(move || {
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("tokio runtime: {e}"))
            .and_then(|rt| rt.block_on(crate::update::check()).map_err(|e| e.to_string()));
        let _ = tx.send(result);
    });
    match pump_until_ready(hwnd, &rx) {
        Some(Ok(Some(info))) => {
            let _ = crate::gui_native::update_dialog::show_update_available(wnd, info);
        }
        Some(Ok(None)) => crate::gui_native::update_dialog::show_up_to_date(hwnd),
        Some(Err(e)) => crate::gui_native::update_dialog::show_check_error(hwnd, &e),
        None => {}
    }
}

/// Wait for a channel while actually pumping this thread's message queue, so
/// timers fire, the tooltip stays current and clicks are handled instead of
/// piling up. The old body only slept, which despite the name blocked the GUI
/// thread for the whole wait — up to the HTTP timeout on "Check for updates".
/// Re-entry into menu actions during the pump is stopped by [`ModalGuard`].
fn pump_until_ready<T>(_hwnd: &w::HWND, rx: &crossbeam_channel::Receiver<T>) -> Option<T> {
    let mut msg = w::MSG::default();
    loop {
        match rx.try_recv() {
            Ok(v) => return Some(v),
            Err(crossbeam_channel::TryRecvError::Disconnected) => return None,
            Err(crossbeam_channel::TryRecvError::Empty) => {}
        }
        while w::PeekMessage(&mut msg, None, 0, 0, co::PM::REMOVE) {
            if msg.message == co::WM::QUIT {
                // Keep the shutdown moving: put it back for the main loop.
                w::PostQuitMessage(msg.wParam as i32);
                return None;
            }
            w::TranslateMessage(&msg);
            unsafe {
                w::DispatchMessage(&msg);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Bring the window this thread has open to the front: the topmost visible,
/// enabled top-level window other than the hidden tray window. While a modal
/// is up its owner is disabled, so that is the dialog the user must answer.
fn focus_open_window(tray_hwnd: &w::HWND) {
    let mut target: Option<w::HWND> = None;
    let _ = w::EnumThreadWindows(w::GetCurrentThreadId(), |hwnd: w::HWND| {
        if hwnd.ptr() != tray_hwnd.ptr() && hwnd.IsWindowVisible() && hwnd.IsWindowEnabled() {
            target = Some(hwnd);
            return false;
        }
        true
    });
    if let Some(window) = target {
        window.SetForegroundWindow();
    }
}

thread_local! {
    /// True while a menu action (possibly a modal dialog) is executing on the
    /// GUI thread. The tray menu stays reachable during a modal's message
    /// loop — DialogBoxParam still dispatches messages posted to the owner —
    /// so without this a second config editor could be opened over the first
    /// and silently discard whichever saved first.
    static MODAL_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// RAII claim on "a menu action is running". `acquire` returns None when one
/// already is; the flag clears on drop, surviving every early return.
struct ModalGuard;

impl ModalGuard {
    fn acquire() -> Option<ModalGuard> {
        MODAL_ACTIVE.with(|f| {
            if f.get() {
                None
            } else {
                f.set(true);
                Some(ModalGuard)
            }
        })
    }
}

impl Drop for ModalGuard {
    fn drop(&mut self) {
        MODAL_ACTIVE.with(|f| f.set(false));
    }
}

/// Open an instance's newest log, or its folder when it has none yet.
fn open_logs(hwnd: &w::HWND, name: &str) {
    let dir = crate::logging::instance_log_dir(name);
    // Logs live in logs/<name>/<date>.log, so the newest file in the
    // instance's own folder is the one wanted.
    let target = match crate::logging::newest_log_file(&dir) {
        Some(path) => path,
        None if dir.is_dir() => dir,
        None => {
            let _ = hwnd.MessageBox(
                &format!("{name} has not written any logs yet."),
                "TT Spotify",
                co::MB::OK | co::MB::ICONINFORMATION,
            );
            return;
        }
    };
    open_path(&target);
}

/// Hand a path to the shell's default handler.
fn open_path(path: &std::path::Path) {
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // `start` via cmd keeps the shell "open" verb, so an unassociated file
    // offers the "Open with" picker instead of failing.
    let mut cmd = std::process::Command::new("cmd");
    cmd.args(["/c", "start", "", &abs.display().to_string()]);
    crate::proc::hide_console_window(&mut cmd);
    if let Err(e) = cmd.spawn() {
        tracing::error!("Could not open {}: {e}", abs.display());
    }
}

/// Load configs and start every bot, prompting to create one if none exist.
fn start_bots(wnd: &gui::WindowMain, tray: &Rc<Tray>) {
    let hwnd = wnd.hwnd();
    if tray.exiting.get() {
        return;
    }
    let names = { tray.manager.borrow_mut().load_configs() };
    if names.is_empty() {
        // Held through the prompt and the editor it opens: without it the icon
        // opened the menu over them, and Add Server there started a second editor.
        let Some(_guard) = ModalGuard::acquire() else {
            return;
        };
        let prompt = no_config_prompt(tray.manager.borrow().config_problems());
        let answer = hwnd.MessageBox(
            &prompt,
            "TT Spotify - No Configurations",
            co::MB::YESNO | co::MB::ICONQUESTION,
        );
        if matches!(answer, Ok(co::DLGID::YES)) {
            add_server(wnd, tray);
            return;
        }
    } else {
        let mut m = tray.manager.borrow_mut();
        for name in &names {
            m.start(name);
        }
    }
    update_tooltip(hwnd, tray);
}

/// What the first-run prompt says when no bot could be loaded. A config that
/// exists but cannot be used is named, so a typo is not read as "no configs".
fn no_config_prompt(problems: &[String]) -> String {
    let found = if problems.is_empty() {
        "No config files found.".to_string()
    } else {
        format!("No usable config files found.\n\n{}", problems.join("\n"))
    };
    format!(
        "{found}\n\nWould you like to create one now?\n\n\
         You can also create one later from the tray menu (Add Server)."
    )
}

/// Act on the startup update check, once.
fn poll_startup_update(wnd: &gui::WindowMain, tray: &Rc<Tray>) {
    let Some(rx) = &tray.update_rx else { return };
    if tray.update_done.get() {
        return;
    }
    let result = match rx.try_recv() {
        Ok(result) => result,
        // Not yet — keep polling.
        Err(crossbeam_channel::TryRecvError::Empty) => return,
        // The worker died without sending (a panic in the check). Nothing
        // depends on the result — bots started at wm_create — but the flag
        // stops the timer polling a dead channel every 200 ms forever.
        Err(crossbeam_channel::TryRecvError::Disconnected) => {
            tracing::warn!("The startup update check ended without reporting");
            tray.update_done.set(true);
            return;
        }
    };
    tray.update_done.set(true);
    if let Some(info) = result {
        // Bots are already running; accepting the update stops them all
        // through the relaunch hook, declining changes nothing. The return
        // value only mattered when startup was gated on this dialog.
        let _ = crate::gui_native::update_dialog::show_update_available(wnd, info);
    }
}

/// Offer the new YouTube tools once, when an update left only the old ones.
/// The tray relaunches into a new version with no terminal to prompt in, so
/// this is the only place an upgraded Windows install hears about it.
fn poll_tools_offer(wnd: &gui::WindowMain, tray: &Rc<Tray>) {
    if tray.tools_offer_done.get() || tray.exiting.get() {
        return;
    }
    // After the update offer: accepting an update relaunches the tray anyway.
    if tray.update_rx.is_some() && !tray.update_done.get() {
        return;
    }
    let offer = match tray.tools_offer_rx.try_recv() {
        Ok(offer) => offer,
        Err(crossbeam_channel::TryRecvError::Empty) => return,
        Err(crossbeam_channel::TryRecvError::Disconnected) => false,
    };
    tray.tools_offer_done.set(true);
    if !offer {
        return;
    }
    let answer = wnd.hwnd().MessageBox(
        crate::gui_native::youtube_tools::UPGRADE_OFFER,
        "YouTube tools",
        co::MB::YESNO | co::MB::ICONQUESTION,
    );
    if matches!(answer, Ok(co::DLGID::YES)) {
        crate::gui_native::progress_dialog::run(wnd, "Install YouTube tools", |p| {
            crate::gui_native::progress_dialog::youtube_install(p)
        });
        tray.facts.borrow().mark_stale();
    }
}

/// Blocking startup update check on a fresh runtime, capped so a slow network
/// cannot stall bot startup.
fn check_for_update() -> Option<crate::update::UpdateInfo> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    rt.block_on(async {
        match tokio::time::timeout(std::time::Duration::from_secs(8), crate::update::check()).await
        {
            Ok(Ok(info)) => info,
            _ => None,
        }
    })
}

/// Tell the user when a sign-in failed.
///
/// Success stays quiet: the menu label becomes "Spotify: signed in", which is
/// the confirmation. A failure has no such signal, and saying nothing left the
/// user watching a browser close with no idea whether it had worked.
fn report_auth_outcome(hwnd: &w::HWND, tray: &Rc<Tray>) {
    while let Ok(result) = tray.auth_rx.try_recv() {
        if let Err(e) = result {
            let _ = hwnd.MessageBox(
                &format!("Could not sign in to Spotify.

{e}"),
                "TT Spotify",
                co::MB::OK | co::MB::ICONERROR,
            );
        }
    }
}

/// Ask how to sign in to Spotify, then sign in that way.
fn sign_in_spotify(hwnd: &w::HWND, wnd: &gui::WindowMain, tray: &Rc<Tray>) {
    use crate::gui_native::signin_dialog::{self, PairOutcome};
    use crate::spotify::auth::SignInMethod;
    match signin_dialog::choose(wnd) {
        Some(SignInMethod::Browser) => {
            spawn_spotify_auth(tray.facts.borrow().staleness_flag(), tray.auth_tx.clone())
        }
        Some(SignInMethod::Code) => {
            let outcome = signin_dialog::pair(wnd);
            tray.facts.borrow().mark_stale();
            match outcome {
                PairOutcome::SignedIn => {
                    let _ = hwnd.MessageBox(
                        "Signed in to Spotify. The login is saved for every bot here.",
                        "TT Spotify",
                        co::MB::OK | co::MB::ICONINFORMATION,
                    );
                }
                PairOutcome::Failed(e) => {
                    let _ = hwnd.MessageBox(
                        &format!("Could not sign in to Spotify.

{e}"),
                        "TT Spotify",
                        co::MB::OK | co::MB::ICONERROR,
                    );
                }
                PairOutcome::Cancelled => {}
            }
        }
        None => {}
    }
}

/// Re-authenticate with Spotify. The browser drives the sign-in, so this runs
/// on a worker thread and reports the outcome back through a channel.
fn spawn_spotify_auth(
    facts_stale: std::sync::Arc<std::sync::atomic::AtomicBool>,
    outcome: crossbeam_channel::Sender<Result<(), String>>,
) {
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(e) => {
                tracing::error!("Spotify auth: tokio runtime failed: {e}");
                let _ = outcome.send(Err(format!("could not start the sign-in: {e}")));
                return;
            }
        };
        let mut auth = crate::spotify::auth::SpotifyAuth::new();
        match rt.block_on(auth.reauthenticate()) {
            Ok(_) => {
                tracing::info!("Spotify re-authentication successful");
                let _ = outcome.send(Ok(()));
            }
            Err(e) => {
                tracing::error!("Spotify re-authentication failed: {e}");
                let _ = outcome.send(Err(e.to_string()));
            }
        }
        // Signed-in state just changed; the next menu must read it again
        // rather than showing the stale label for up to 15 seconds.
        facts_stale.store(true, std::sync::atomic::Ordering::Relaxed);
    });
}



#[cfg(test)]
mod hmenu_tests {
    use super::*;

    fn facts() -> MenuFacts {
        MenuFacts {
            spotify_signed_in: false,
            youtube_installed: false,
            spotify_user: None,
        }
    }

    fn bot(name: &str, running: bool) -> (String, String, bool) {
        (name.to_string(), "Connected, Idle".to_string(), running)
    }

    /// Build a real Win32 menu from the model and hand it to `check`.
    /// The menu is destroyed afterwards even if `check` fails.
    fn with_menu(bots: &[(String, String, bool)], check: impl FnOnce(&w::HMENU, &super::super::menu::MenuModel)) {
        let model = MenuBuilder::new().build(bots, facts());
        let mut hmenu = build_hmenu(&model.entries).expect("menu should build");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(&hmenu, &model)));
        let _ = hmenu.DestroyMenu();
        if let Err(e) = result {
            std::panic::resume_unwind(e);
        }
    }

    #[test]
    fn the_model_becomes_a_real_menu_of_the_right_shape() {
        // Guards the translation from model to Win32: a separator appended as
        // a string, or a submenu appended as an item, would still "work"
        // enough to compile and then look wrong on screen.
        with_menu(&[bot("alpha", true)], |hmenu, model| {
            let count = hmenu.GetMenuItemCount().expect("count");
            assert_eq!(
                count as usize,
                model.entries.len(),
                "every top-level entry should appear exactly once"
            );
        });
    }

    #[test]
    fn a_bot_becomes_a_submenu_holding_its_commands() {
        with_menu(&[bot("alpha", true)], |hmenu, _| {
            let sub = hmenu.GetSubMenu(0).expect("the first entry should be a submenu");
            // Start, Stop, Restart, separator, View Logs, Edit Config,
            // Remove Server.
            assert_eq!(sub.GetMenuItemCount().expect("sub count"), 7);
        });
    }

    #[test]
    fn command_ids_survive_into_the_menu() {
        // If ids were dropped or renumbered on the way into Win32, clicks would
        // resolve to the wrong action or to nothing.
        with_menu(&[bot("alpha", false)], |hmenu, model| {
            let sub = hmenu.GetSubMenu(0).expect("submenu");
            let start_id = sub.GetMenuItemID(0).expect("first command should have an id");
            assert_eq!(
                model.action(start_id),
                Some(&MenuAction::Bot {
                    name: "alpha".to_string(),
                    action: BotAction::Start
                }),
                "the id Win32 reports must be the one the model assigned"
            );
        });
    }

    #[test]
    fn a_running_bot_has_start_greyed_and_stop_available() {
        // Queried by command id, not by position: winsafe's GetMenuState sends
        // the by-position flag as 1 instead of MF_BYPOSITION (0x400), so
        // IdPos::Pos does not address what it claims to. By-command passes
        // MF_BYCOMMAND (0) and is unaffected.
        with_menu(&[bot("alpha", true)], |hmenu, model| {
            let sub = hmenu.GetSubMenu(0).expect("submenu");
            let id_of = |want: BotAction| -> u16 {
                (0..sub.GetMenuItemCount().expect("count") as i32)
                    .filter_map(|i| sub.GetMenuItemID(i))
                    .find(|id| {
                        matches!(model.action(*id), Some(MenuAction::Bot { action, .. }) if *action == want)
                    })
                    .unwrap_or_else(|| panic!("no menu item for {want:?}"))
            };

            let start = sub
                .GetMenuState(w::IdPos::Id(id_of(BotAction::Start)))
                .expect("start state");
            let stop = sub
                .GetMenuState(w::IdPos::Id(id_of(BotAction::Stop)))
                .expect("stop state");
            assert!(start.has(co::MF::GRAYED), "Start should be greyed while running");
            assert!(!stop.has(co::MF::GRAYED), "Stop should be available while running");
        });
    }

    #[test]
    fn a_stopped_bot_has_stop_greyed_and_start_available() {
        with_menu(&[bot("idle", false)], |hmenu, model| {
            let sub = hmenu.GetSubMenu(0).expect("submenu");
            let id_of = |want: BotAction| -> u16 {
                (0..sub.GetMenuItemCount().expect("count") as i32)
                    .filter_map(|i| sub.GetMenuItemID(i))
                    .find(|id| {
                        matches!(model.action(*id), Some(MenuAction::Bot { action, .. }) if *action == want)
                    })
                    .unwrap_or_else(|| panic!("no menu item for {want:?}"))
            };
            let start = sub
                .GetMenuState(w::IdPos::Id(id_of(BotAction::Start)))
                .expect("start state");
            let stop = sub
                .GetMenuState(w::IdPos::Id(id_of(BotAction::Stop)))
                .expect("stop state");
            assert!(!start.has(co::MF::GRAYED), "Start should be available when stopped");
            assert!(stop.has(co::MF::GRAYED), "Stop should be greyed when stopped");
        });
    }

    #[test]
    fn labels_reach_the_menu_intact() {
        with_menu(&[bot("alpha", true)], |hmenu, _| {
            let label = hmenu.GetMenuString(w::IdPos::Pos(0)).expect("submenu label");
            assert!(label.contains("alpha"), "got: {label}");
        });
    }

    #[test]
    fn a_menu_with_no_bots_still_has_the_global_commands() {
        with_menu(&[], |hmenu, model| {
            assert_eq!(
                hmenu.GetMenuItemCount().expect("count") as usize,
                model.entries.len()
            );
            assert!(model.entries.len() >= 5, "expected the global commands");
        });
    }
}

/// The window itself is Windows' job; the wording it shows is ours.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clear_prompt_reads_as_one_sentence_per_line() {
        let text = clear_cache_prompt(56 * 1024 * 1024);
        assert!(text.starts_with("Clear 56 MB of cached music?"));
        assert!(
            !text.contains("  "),
            "no run of spaces should reach the box: {text:?}"
        );
        assert!(
            text.contains("The tracks will be downloaded again"),
            "the sentence must not be broken up: {text:?}"
        );
    }

    #[test]
    fn with_no_configs_the_prompt_offers_to_create_one() {
        let text = no_config_prompt(&[]);
        assert!(text.starts_with("No config files found."), "got: {text:?}");
        assert!(text.contains("create one now?"));
    }

    #[test]
    fn an_unusable_config_is_named_rather_than_called_missing() {
        let problems = ["broken.json is not valid: EOF while parsing".to_string()];
        let text = no_config_prompt(&problems);
        assert!(!text.contains("No config files found"), "got: {text:?}");
        assert!(text.contains("broken.json is not valid: EOF while parsing"), "got: {text:?}");
        assert!(text.contains("create one now?"));
    }

    #[test]
    fn the_clear_prompt_says_the_cache_is_shared() {
        let text = clear_cache_prompt(0);
        assert!(text.contains("shared by every bot"));
    }
}
