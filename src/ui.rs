use crate::desktop::{remove_desktop_shortcut, save_config_and_create_desktop_entry};
use crate::detector::{
    default_gamemode, default_sync_mode, discover_installed_games, find_existing_doors_config,
    DoorsGameConfig, InstallPlan, SyncMode,
};
use crate::disks::{discover_disks, format_size_si, real_user_home};
use crate::i18n::tr;
use crate::icon::{extract_exe_icon_png_bytes, extract_exe_icon_to_png};
use crate::installer::execute_install;
use crate::mover::{
    are_move_endpoints_available, calculate_dir_size_and_count, cleanup_pending_move,
    delete_dir_with_progress, execute_move, find_disk_index_for_container, load_pending_moves,
    plan_move, MoveOutcome, MoveProgress, PendingMove,
};
use crate::proton::{
    discover_proton_tools, has_fsr4_supported_gpu, has_host_binary, has_vkbasalt, spawn_winecfg,
    spawn_winetricks, spawn_with_proton_config, stop_game_in_prefix, wait_for_prefix_wineserver,
    ProtonTool,
};
use crate::proton_manager::ManagedProton;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use once_cell::sync::Lazy;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

enum WorkerMessage {
    Progress(f64, String),
    Finished(Result<DoorsGameConfig, String>),
}

enum ProtonInstallMessage {
    Progress(f64, String),
    Finished(Result<String, String>),
}

struct RunningGameHandle {
    tool: ProtonTool,
    pfx_dir: PathBuf,
    child_pid: u32,
    stopping: bool,
}

static RUNNING_GAMES: Lazy<Mutex<HashMap<PathBuf, RunningGameHandle>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

#[derive(Clone)]
struct LibraryCacheData {
    protons: Vec<ProtonTool>,
    games: Vec<DoorsGameConfig>,
}

static LIBRARY_CACHE: Lazy<Mutex<Option<LibraryCacheData>>> = Lazy::new(|| Mutex::new(None));
static LIBRARY_SCAN_GEN: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static RUN_BUTTONS: RefCell<Vec<(PathBuf, glib::WeakRef<gtk4::Button>)>> =
        const { RefCell::new(Vec::new()) };

    static ACTIVE_LIBRARY_WINDOWS: RefCell<Vec<(
        glib::WeakRef<adw::ApplicationWindow>,
        glib::WeakRef<gtk4::Box>,
        glib::WeakRef<adw::ViewStack>,
        glib::WeakRef<gtk4::ToggleButton>,
        glib::WeakRef<gtk4::SearchEntry>,
    )>> = const { RefCell::new(Vec::new()) };
}

fn running_game_state(container_dir: &Path) -> Option<bool> {
    RUNNING_GAMES
        .lock()
        .ok()
        .and_then(|map| map.get(container_dir).map(|h| h.stopping))
}

fn apply_run_button_state(btn: &gtk4::Button, running_stopping: Option<bool>) {
    match running_stopping {
        Some(stopping) => {
            btn.set_label(&tr("Stop"));
            btn.remove_css_class("suggested-action");
            btn.add_css_class("destructive-action");
            btn.set_sensitive(!stopping);
        }
        None => {
            btn.set_label(&tr("Run"));
            btn.remove_css_class("destructive-action");
            btn.add_css_class("suggested-action");
            btn.set_sensitive(true);
        }
    }
}

fn register_run_button(container_dir: &Path, btn: &gtk4::Button) {
    RUN_BUTTONS.with(|btns| {
        let mut list = btns.borrow_mut();
        list.retain(|(_, w)| w.upgrade().is_some());
        list.push((container_dir.to_path_buf(), btn.downgrade()));
    });
}

fn sync_running_buttons() {
    let live: Vec<(PathBuf, gtk4::Button)> = RUN_BUTTONS.with(|btns| {
        let mut list = btns.borrow_mut();
        let mut upgraded = Vec::new();
        list.retain(|(dir, w)| {
            if let Some(btn) = w.upgrade() {
                upgraded.push((dir.clone(), btn));
                true
            } else {
                false
            }
        });
        upgraded
    });

    for (dir, btn) in live {
        apply_run_button_state(&btn, running_game_state(&dir));
    }
}

fn launch_tracked_game(tool: &ProtonTool, cfg: &DoorsGameConfig) {
    if let Ok(mut child) = spawn_with_proton_config(tool, cfg, None) {
        let pid = child.id();
        let container_dir = cfg.container_dir.clone();
        let pfx_dir = container_dir.join("pfx");

        if let Ok(mut map) = RUNNING_GAMES.lock() {
            map.insert(
                container_dir.clone(),
                RunningGameHandle {
                    tool: tool.clone(),
                    pfx_dir: pfx_dir.clone(),
                    child_pid: pid,
                    stopping: false,
                },
            );
        }
        sync_running_buttons();

        let tool_wait = tool.clone();
        let is_hidden = cfg.hidden;
        std::thread::spawn(move || {
            let _discord_guard = if is_hidden {
                crate::discord_rpc::DiscordPresenceGuard::start_doors_presence()
            } else {
                None
            };
            let _ = child.wait();
            wait_for_prefix_wineserver(&tool_wait, &pfx_dir);
            drop(_discord_guard);
            if let Ok(mut map) = RUNNING_GAMES.lock() {
                if let Some(existing) = map.get(&container_dir) {
                    if existing.child_pid == pid {
                        map.remove(&container_dir);
                    }
                }
            }
            glib::idle_add_once(sync_running_buttons);
        });
    }
}

fn request_stop_game(container_dir: &Path) {
    let target = RUNNING_GAMES.lock().ok().and_then(|mut map| {
        let handle = map.get_mut(container_dir)?;
        if handle.stopping {
            return None;
        }
        handle.stopping = true;
        Some((handle.tool.clone(), handle.pfx_dir.clone(), handle.child_pid))
    });

    if let Some((tool, pfx_dir, pid)) = target {
        sync_running_buttons();
        std::thread::spawn(move || {
            stop_game_in_prefix(&tool, &pfx_dir, pid);
        });
    }
}

fn register_library_window(
    win: &adw::ApplicationWindow,
    container: &gtk4::Box,
    stack: &adw::ViewStack,
    show_hidden_btn: &gtk4::ToggleButton,
    search_entry: &gtk4::SearchEntry,
) {
    ACTIVE_LIBRARY_WINDOWS.with(|wins| {
        wins.borrow_mut().retain(|(w, c, s, b, se)| {
            w.upgrade().is_some()
                && c.upgrade().is_some()
                && s.upgrade().is_some()
                && b.upgrade().is_some()
                && se.upgrade().is_some()
        });
        wins.borrow_mut().push((
            win.downgrade(),
            container.downgrade(),
            stack.downgrade(),
            show_hidden_btn.downgrade(),
            search_entry.downgrade(),
        ));
    });
}

fn is_show_hidden_active(win: &adw::ApplicationWindow) -> bool {
    ACTIVE_LIBRARY_WINDOWS.with(|wins| {
        wins.borrow()
            .iter()
            .find_map(|(w, _, _, b, _)| {
                if w.upgrade().as_ref() == Some(win) {
                    b.upgrade().map(|btn| btn.is_active())
                } else {
                    None
                }
            })
            .unwrap_or(false)
    })
}

fn library_search_query(win: &adw::ApplicationWindow) -> String {
    ACTIVE_LIBRARY_WINDOWS.with(|wins| {
        wins.borrow()
            .iter()
            .find_map(|(w, _, _, _, se)| {
                if w.upgrade().as_ref() == Some(win) {
                    se.upgrade().map(|entry| entry.text().to_string())
                } else {
                    None
                }
            })
            .unwrap_or_default()
    })
}

pub fn trigger_library_refresh() {
    let targets: Vec<(adw::ApplicationWindow, gtk4::Box, adw::ViewStack)> =
        ACTIVE_LIBRARY_WINDOWS.with(|wins| {
            let mut list = wins.borrow_mut();
            let mut upgraded = Vec::new();
            list.retain(|(w, c, s, b, se)| {
                if let (Some(win), Some(container), Some(stack)) =
                    (w.upgrade(), c.upgrade(), s.upgrade())
                {
                    if b.upgrade().is_some() && se.upgrade().is_some() {
                        upgraded.push((win, container, stack));
                        return true;
                    }
                }
                false
            });
            upgraded
        });

    for (win, container, stack) in targets {
        stack.set_visible_child_name("games");
        rebuild_library_list(&win, &container);
    }
}

/// Entry point when an `.exe` file is double-clicked or passed via CLI.
pub fn handle_exe_launch(app: &adw::Application, exe_path: PathBuf) {
    if let Some((_cfg_path, cfg)) = find_existing_doors_config(&exe_path) {
        let tools = discover_proton_tools();
        let matched_tool = tools
            .iter()
            .find(|t| {
                t.name == cfg.proton_name
                    || t.dir_path == cfg.proton_dir
                    || t.name.trim_end_matches(" (Steam)") == cfg.proton_name.trim_end_matches(" (Steam)")
            })
            .cloned()
            .or_else(|| tools.into_iter().next());

        if let Some(tool) = matched_tool {
            let target_exe =
                if exe_path.is_file() && !crate::detector::is_auxiliary_exe(&exe_path) {
                    Some(exe_path.as_path())
                } else {
                    None
                };
            let _ = spawn_with_proton_config(&tool, &cfg, target_exe);
            return;
        }
    }

    present_install_window(app, exe_path, None);
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct InstallPreferences {
    #[serde(default)]
    last_disk_root: Option<PathBuf>,
    #[serde(default)]
    last_proton_name: Option<String>,
    #[serde(default)]
    last_proton_dir: Option<PathBuf>,
    #[serde(default)]
    last_run_after: bool,
    #[serde(default)]
    last_desktop_shortcut: bool,
}

fn install_prefs_path() -> PathBuf {
    real_user_home().join(".config/doors/prefs.json")
}

fn load_install_prefs() -> InstallPreferences {
    let path = install_prefs_path();
    fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<InstallPreferences>(&s).ok())
        .unwrap_or_default()
}

fn save_install_prefs(prefs: &InstallPreferences) {
    let path = install_prefs_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(prefs) {
        let _ = fs::write(&path, json);
    }
}

/// Wizard-style minimal install window:
/// Shows extracted .exe icon + program title, Disk row with icon, Proton row with icon, and "Install" button.
pub fn present_install_window(
    app: &adw::Application,
    exe_path: PathBuf,
    on_installed: Option<Rc<dyn Fn()>>,
) {
    let plan = InstallPlan::analyze(&exe_path);
    let disks = discover_disks();
    let protons = discover_proton_tools();

    std::thread::spawn(|| {
        crate::proton_manager::ensure_autostart_updater();
    });
    crate::umu::sync_umu_database_in_background();

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title(&plan.game_name)
        .default_width(460)
        .default_height(420)
        .resizable(false)
        .build();

    let toolbar_view = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    let title_widget = adw::WindowTitle::new("Doors", "");
    header.set_title_widget(Some(&title_widget));

    let about_btn = gtk4::Button::from_icon_name("help-about-symbolic");
    about_btn.set_tooltip_text(Some(&tr("About")));
    header.pack_start(&about_btn);

    let win_for_about = window.downgrade();
    about_btn.connect_clicked(move |_| {
        if let Some(w) = win_for_about.upgrade() {
            present_about_dialog(&w);
        }
    });

    toolbar_view.add_top_bar(&header);

    let main_box = gtk4::Box::new(gtk4::Orientation::Vertical, 20);
    main_box.set_margin_top(12);
    main_box.set_margin_bottom(24);
    main_box.set_margin_start(24);
    main_box.set_margin_end(24);

    // Wizard Hero Header: Extracted .exe icon + Title + .exe filename
    let hero_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    hero_box.set_halign(gtk4::Align::Center);

    let exe_icon = build_exe_preview_image(&exe_path, 68);
    exe_icon.add_css_class("icon-dropshadow");
    exe_icon.set_halign(gtk4::Align::Center);
    exe_icon.set_margin_bottom(4);
    hero_box.append(&exe_icon);

    let name_label = gtk4::Label::new(Some(&plan.game_name));
    name_label.add_css_class("title-2");
    name_label.set_wrap(true);
    name_label.set_justify(gtk4::Justification::Center);
    hero_box.append(&name_label);

    if let Some(exe_fname) = exe_path.file_name().and_then(|n| n.to_str()) {
        let sub_label = gtk4::Label::new(Some(exe_fname));
        sub_label.add_css_class("dim-label");
        sub_label.add_css_class("caption");
        hero_box.append(&sub_label);
    }

    main_box.append(&hero_box);

    let prefs_group = adw::PreferencesGroup::new();

    // 1. Disk selection row with harddisk icon
    let disk_strings: Vec<String> = if disks.is_empty() {
        vec![tr("No disks found")]
    } else {
        disks.iter().map(|d| d.display_row()).collect()
    };
    let disk_str_refs: Vec<&str> = disk_strings.iter().map(|s| s.as_str()).collect();
    let disk_model = gtk4::StringList::new(&disk_str_refs);
    let disk_row = adw::ComboRow::builder()
        .title(tr("Disk"))
        .model(&disk_model)
        .build();
    let disk_icon = gtk4::Image::from_icon_name("drive-harddisk-symbolic");
    disk_row.add_prefix(&disk_icon);

    let saved_prefs = load_install_prefs();

    if let Some(saved_disk_idx) = saved_prefs
        .last_disk_root
        .as_ref()
        .and_then(|root| disks.iter().position(|d| &d.doors_root == root))
    {
        disk_row.set_selected(saved_disk_idx as u32);
    } else if disks.len() > 1 {
        disk_row.set_selected(1);
    }

    // 2. Proton selection row with layer/addon icon
    let proton_strings: Vec<String> = if protons.is_empty() {
        vec![tr("compatibilitytools.d is empty")]
    } else {
        protons.iter().map(|p| p.name.clone()).collect()
    };
    let proton_str_refs: Vec<&str> = proton_strings.iter().map(|s| s.as_str()).collect();
    let proton_model = gtk4::StringList::new(&proton_str_refs);
    let proton_row = adw::ComboRow::builder()
        .title(tr("Proton"))
        .model(&proton_model)
        .build();
    let proton_icon = gtk4::Image::from_icon_name("application-x-addon-symbolic");
    proton_row.add_prefix(&proton_icon);

    if let Some(saved_proton_idx) = protons.iter().position(|p| {
        saved_prefs
            .last_proton_name
            .as_deref()
            .is_some_and(|n| p.name == n)
            || saved_prefs
                .last_proton_dir
                .as_ref()
                .is_some_and(|d| &p.dir_path == d)
    }) {
        proton_row.set_selected(saved_proton_idx as u32);
    }

    // 3. UMU Database check: resolved via multi-signal PE metadata + title/filename analysis in `InstallPlan`
    let (umu_row, umu_matched_id) = if let Some(ref matched) = plan.umu_match {
        let row = adw::SwitchRow::builder()
            .title(tr("Game Fixes (UMU Prefix)"))
            .subtitle(format!(
                "{} ({} • {})",
                tr("Automatic game fixes detected"),
                matched.title,
                matched.umu_id
            ))
            .active(true)
            .build();
        let umu_icon = gtk4::Image::from_icon_name("system-run-symbolic");
        row.add_prefix(&umu_icon);
        (Some(row), Some(matched.umu_id.clone()))
    } else {
        (None, None)
    };

    // 4. "Run after installation" SwitchRow (remembers last choice, off by default)
    let run_after_row = adw::SwitchRow::builder()
        .title(tr("Run after installation"))
        .active(saved_prefs.last_run_after)
        .build();
    let run_icon = gtk4::Image::from_icon_name("media-playback-start-symbolic");
    run_after_row.add_prefix(&run_icon);

    // 5. "Desktop Shortcut" SwitchRow (remembers last choice, off by default)
    let desktop_shortcut_row = adw::SwitchRow::builder()
        .title(tr("Desktop Shortcut"))
        .active(saved_prefs.last_desktop_shortcut)
        .build();
    let desktop_icon = gtk4::Image::from_icon_name("video-display-symbolic");
    desktop_shortcut_row.add_prefix(&desktop_icon);

    prefs_group.add(&disk_row);
    prefs_group.add(&proton_row);
    if let Some(ref row) = umu_row {
        prefs_group.add(row);
    }
    prefs_group.add(&run_after_row);
    prefs_group.add(&desktop_shortcut_row);
    main_box.append(&prefs_group);

    // "Install" button
    let install_btn = gtk4::Button::with_label(&tr("Install"));
    install_btn.add_css_class("suggested-action");
    install_btn.add_css_class("pill");
    install_btn.set_halign(gtk4::Align::Center);
    install_btn.set_width_request(190);

    if disks.is_empty() || protons.is_empty() {
        install_btn.set_sensitive(false);
    }

    main_box.append(&install_btn);

    // Progress section (hidden until "Install" is clicked)
    let progress_box = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    progress_box.set_visible(false);

    let progress_bar = gtk4::ProgressBar::new();
    progress_bar.set_show_text(true);

    let status_label = gtk4::Label::new(None);
    status_label.add_css_class("dim-label");
    status_label.set_wrap(true);

    progress_box.append(&progress_bar);
    progress_box.append(&status_label);
    main_box.append(&progress_box);

    toolbar_view.set_content(Some(&main_box));
    window.set_content(Some(&toolbar_view));

    let window_weak = window.downgrade();
    let disk_row_weak = disk_row.downgrade();
    let proton_row_weak = proton_row.downgrade();
    let umu_row_weak = umu_row.as_ref().map(|r| r.downgrade());
    let umu_id_clone = umu_matched_id.clone();
    let run_after_weak = run_after_row.downgrade();
    let desktop_shortcut_weak = desktop_shortcut_row.downgrade();
    let progress_box_weak = progress_box.downgrade();
    let progress_bar_weak = progress_bar.downgrade();
    let status_label_weak = status_label.downgrade();

    let on_installed_for_click = on_installed.clone();
    install_btn.connect_clicked(move |btn| {
        let Some(disk_row_obj) = disk_row_weak.upgrade() else {
            return;
        };
        let Some(proton_row_obj) = proton_row_weak.upgrade() else {
            return;
        };
        let Some(run_after_obj) = run_after_weak.upgrade() else {
            return;
        };
        let Some(desktop_shortcut_obj) = desktop_shortcut_weak.upgrade() else {
            return;
        };
        let umu_row_obj = umu_row_weak.as_ref().and_then(|w| w.upgrade());

        let on_installed_clone = on_installed_for_click.clone();
        let disk_idx = disk_row_obj.selected() as usize;
        let proton_idx = proton_row_obj.selected() as usize;
        let run_after = run_after_obj.is_active();
        let create_desktop = desktop_shortcut_obj.is_active();
        let use_umu = umu_row_obj.as_ref().map(|r| r.is_active()).unwrap_or(false);
        let umu_id = if use_umu { umu_id_clone.clone() } else { None };

        let Some(selected_disk) = disks.get(disk_idx).cloned() else {
            return;
        };
        let Some(selected_proton) = protons.get(proton_idx).cloned() else {
            return;
        };

        save_install_prefs(&InstallPreferences {
            last_disk_root: Some(selected_disk.doors_root.clone()),
            last_proton_name: Some(selected_proton.name.clone()),
            last_proton_dir: Some(selected_proton.dir_path.clone()),
            last_run_after: run_after,
            last_desktop_shortcut: create_desktop,
        });

        btn.set_visible(false);
        if let Some(ref r) = umu_row_obj {
            r.set_sensitive(false);
        }
        run_after_obj.set_sensitive(false);
        desktop_shortcut_obj.set_sensitive(false);
        disk_row_obj.set_sensitive(false);
        proton_row_obj.set_sensitive(false);
        if let Some(pb) = progress_box_weak.upgrade() {
            pb.set_visible(true);
        }
        if let Some(pbar) = progress_bar_weak.upgrade() {
            pbar.set_fraction(0.02);
        }
        if let Some(lbl) = status_label_weak.upgrade() {
            lbl.set_text(&tr("Starting..."));
        }

        let (tx, rx) = mpsc::channel::<WorkerMessage>();
        let plan_for_thread = plan.clone();

        std::thread::spawn(move || {
            let tx_progress = tx.clone();
            let result = execute_install(
                &plan_for_thread,
                &selected_disk,
                &selected_proton,
                run_after,
                create_desktop,
                use_umu,
                umu_id,
                move |fraction, msg| {
                    let _ = tx_progress.send(WorkerMessage::Progress(fraction, msg));
                },
            );
            match result {
                Ok(cfg) => {
                    let _ = tx.send(WorkerMessage::Finished(Ok(cfg)));
                }
                Err(err) => {
                    let _ = tx.send(WorkerMessage::Finished(Err(err.to_string())));
                }
            }
        });

        let progress_bar_ui = progress_bar_weak.clone();
        let status_label_ui = status_label_weak.clone();
        let btn_ui = btn.downgrade();
        let umu_row_ui = umu_row_weak.clone();
        let run_after_ui = run_after_weak.clone();
        let desktop_shortcut_ui = desktop_shortcut_weak.clone();
        let disk_row_ui = disk_row_weak.clone();
        let proton_row_ui = proton_row_weak.clone();
        let progress_box_ui = progress_box_weak.clone();
        let win_weak = window_weak.clone();

        glib::timeout_add_local(Duration::from_millis(50), move || {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    WorkerMessage::Progress(frac, text) => {
                        if let Some(pbar) = progress_bar_ui.upgrade() {
                            pbar.set_fraction(frac.clamp(0.0, 1.0));
                            pbar.set_text(Some(&format!("{:.0}%", frac * 100.0)));
                        }
                        if let Some(lbl) = status_label_ui.upgrade() {
                            lbl.set_text(&text);
                        }
                    }
                    WorkerMessage::Finished(Ok(cfg)) => {
                        if let Some(pbar) = progress_bar_ui.upgrade() {
                            pbar.set_fraction(1.0);
                        }
                        if let Some(lbl) = status_label_ui.upgrade() {
                            lbl.set_text(&tr("Completed!"));
                        }

                        let shortcuts = crate::detector::discover_install_shortcuts(
                            &cfg.container_dir,
                            &cfg.name,
                        );
                        if shortcuts.len() >= 2 {
                            if let Some(win) = win_weak.upgrade() {
                                let win_close = win_weak.clone();
                                let on_inst = on_installed_clone.clone();
                                present_shortcut_picker_dialog(
                                    &win,
                                    cfg,
                                    shortcuts,
                                    Rc::new(move || {
                                        if let Some(w) = win_close.upgrade() {
                                            w.close();
                                        }
                                        if let Some(ref cb) = on_inst {
                                            cb();
                                        }
                                        trigger_library_refresh();
                                    }),
                                );
                                return glib::ControlFlow::Break;
                            }
                        }

                        if let Some(win) = win_weak.upgrade() {
                            win.close();
                        }
                        if let Some(ref cb) = on_installed_clone {
                            cb();
                        }
                        trigger_library_refresh();
                        return glib::ControlFlow::Break;
                    }
                    WorkerMessage::Finished(Err(err_msg)) => {
                        if let Some(pbox) = progress_box_ui.upgrade() {
                            pbox.set_visible(false);
                        }
                        if let Some(pbar) = progress_bar_ui.upgrade() {
                            pbar.set_fraction(0.0);
                            pbar.set_text(None);
                        }
                        if let Some(lbl) = status_label_ui.upgrade() {
                            lbl.set_text("");
                        }
                        if let Some(b) = btn_ui.upgrade() {
                            b.set_visible(true);
                        }
                        if let Some(r) = umu_row_ui.as_ref().and_then(|w| w.upgrade()) {
                            r.set_sensitive(true);
                        }
                        if let Some(r) = run_after_ui.upgrade() {
                            r.set_sensitive(true);
                        }
                        if let Some(r) = desktop_shortcut_ui.upgrade() {
                            r.set_sensitive(true);
                        }
                        if let Some(r) = disk_row_ui.upgrade() {
                            r.set_sensitive(true);
                        }
                        if let Some(r) = proton_row_ui.upgrade() {
                            r.set_sensitive(true);
                        }
                        if let Some(win) = win_weak.upgrade() {
                            let alert = adw::AlertDialog::builder()
                                .heading(&tr("Installation Failed"))
                                .body(&err_msg)
                                .build();
                            alert.add_response("ok", &tr("OK"));
                            alert.set_default_response(Some("ok"));
                            alert.set_close_response("ok");
                            alert.choose(&win, gio::Cancellable::NONE, |_| {});
                        }
                        return glib::ControlFlow::Break;
                    }
                }
            }
            glib::ControlFlow::Continue
        });
    });

    window.present();
}

/// Extract `.exe` / `.msi` icon in-memory directly from the file itself and create a `gtk4::Image`
/// (with default fallback symbolic icon if the file has no embedded icon).
fn build_exe_preview_image(exe_path: &std::path::Path, size: i32) -> gtk4::Image {
    if let Some(png_bytes) = extract_exe_icon_png_bytes(exe_path, None) {
        let gbytes = glib::Bytes::from_owned(png_bytes);
        if let Ok(texture) = gdk4::Texture::from_bytes(&gbytes) {
            let img = gtk4::Image::from_paintable(Some(&texture));
            img.set_pixel_size(size);
            return img;
        }
    }
    let fallback = gtk4::Image::from_icon_name("input-gaming-symbolic");
    fallback.set_pixel_size(size);
    fallback
}

/// Present the About dialog (matching zapret-gtk's AboutDialog design).
pub fn present_about_dialog(parent: &impl IsA<gtk4::Window>) {
    let icon_bytes = glib::Bytes::from_static(include_bytes!("../data/io.github.Taygun86.Doors.png"));
    let logo_texture = gdk4::Texture::from_bytes(&icon_bytes).ok();

    let mut builder = gtk4::AboutDialog::builder()
        .transient_for(parent)
        .modal(true)
        .program_name("Doors")
        .version("0.7.2 Beta")
        .comments(tr("Minimal GTK4/Libadwaita Windows (.exe) game installer and runner for Linux."))
        .website("https://github.com/Taygun86/Doors")
        .copyright("© 2026 Doors")
        .license_type(gtk4::License::Gpl30);

    if let Some(ref texture) = logo_texture {
        builder = builder.logo(texture);
    }

    let about = builder.build();
    about.present();
}

/// Library window when Doors is opened directly from the application menu.
pub fn present_library_window(app: &adw::Application) {
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Doors")
        .default_width(640)
        .default_height(480)
        .build();

    let toolbar_view = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();

    let add_btn = gtk4::Button::from_icon_name("list-add-symbolic");
    add_btn.set_tooltip_text(Some(&tr("Install .exe")));
    header.pack_start(&add_btn);

    let show_hidden_btn = gtk4::ToggleButton::builder()
        .icon_name("view-reveal-symbolic")
        .tooltip_text(tr("Show Hidden Games"))
        .build();
    header.pack_start(&show_hidden_btn);

    let about_btn = gtk4::Button::from_icon_name("help-about-symbolic");
    about_btn.set_tooltip_text(Some(&tr("About")));
    header.pack_end(&about_btn);

    let win_for_about = window.downgrade();
    about_btn.connect_clicked(move |_| {
        if let Some(w) = win_for_about.upgrade() {
            present_about_dialog(&w);
        }
    });

    // ViewStack for Games and Protons tabs
    let view_stack = adw::ViewStack::new();

    let content_holder = Rc::new(RefCell::new(gtk4::Box::new(
        gtk4::Orientation::Vertical,
        0,
    )));

    let games_page = view_stack.add_titled(&*content_holder.borrow(), Some("games"), &tr("Games"));
    games_page.set_icon_name(Some("input-gaming-symbolic"));

    // 2nd page: Protons
    let protons_box = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    protons_box.set_vexpand(true);
    protons_box.set_hexpand(true);
    let protons_page = view_stack.add_titled(&protons_box, Some("protons"), &tr("Protons"));
    protons_page.set_icon_name(Some("application-x-addon-symbolic"));

    build_protons_page(&window, &protons_box);
    std::thread::spawn(|| {
        crate::proton_manager::ensure_autostart_updater();
        let _ = crate::proton_manager::run_background_update();
    });
    crate::umu::sync_umu_database_in_background();

    let view_switcher = adw::ViewSwitcher::builder()
        .stack(&view_stack)
        .policy(adw::ViewSwitcherPolicy::Wide)
        .build();

    let search_entry = gtk4::SearchEntry::builder()
        .placeholder_text(tr("Search games..."))
        .width_request(280)
        .build();

    let title_stack = gtk4::Stack::builder()
        .transition_type(gtk4::StackTransitionType::Crossfade)
        .transition_duration(150)
        .build();
    title_stack.add_named(&view_switcher, Some("switcher"));
    title_stack.add_named(&search_entry, Some("search"));
    title_stack.set_visible_child_name("switcher");

    header.set_title_widget(Some(&title_stack));

    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&view_stack));
    window.set_content(Some(&toolbar_view));

    register_library_window(
        &window,
        &content_holder.borrow(),
        &view_stack,
        &show_hidden_btn,
        &search_entry,
    );

    {
        let win_for_search = window.downgrade();
        let cont_for_search = content_holder.borrow().downgrade();
        let title_stack_for_search = title_stack.downgrade();
        search_entry.connect_search_changed(move |entry| {
            if entry.text().is_empty() {
                if let Some(ts) = title_stack_for_search.upgrade() {
                    if ts.visible_child_name().as_deref() == Some("search") {
                        ts.set_visible_child_name("switcher");
                    }
                }
            }
            if let (Some(w), Some(c)) = (win_for_search.upgrade(), cont_for_search.upgrade()) {
                render_library_from_cache_or_scan(&w, &c);
            }
        });
    }

    {
        let title_stack_for_stop = title_stack.downgrade();
        search_entry.connect_stop_search(move |entry| {
            entry.set_text("");
            if let Some(ts) = title_stack_for_stop.upgrade() {
                ts.set_visible_child_name("switcher");
            }
        });
    }

    {
        let key_ctrl = gtk4::EventControllerKey::new();
        key_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let title_stack_for_key = title_stack.downgrade();
        let search_entry_for_key = search_entry.downgrade();
        let view_stack_for_key = view_stack.downgrade();
        key_ctrl.connect_key_pressed(move |_, keyval, _, state| {
            let Some(ts) = title_stack_for_key.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let Some(se) = search_entry_for_key.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let Some(vs) = view_stack_for_key.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let in_search = ts.visible_child_name().as_deref() == Some("search");
            if keyval == gtk4::gdk::Key::Escape && in_search {
                se.set_text("");
                ts.set_visible_child_name("switcher");
                return glib::Propagation::Stop;
            }

            if state.contains(gtk4::gdk::ModifierType::CONTROL_MASK)
                && (keyval == gtk4::gdk::Key::f || keyval == gtk4::gdk::Key::F)
            {
                vs.set_visible_child_name("games");
                ts.set_visible_child_name("search");
                se.grab_focus();
                return glib::Propagation::Stop;
            }

            if !in_search
                && !state.intersects(
                    gtk4::gdk::ModifierType::CONTROL_MASK
                        | gtk4::gdk::ModifierType::ALT_MASK
                        | gtk4::gdk::ModifierType::SUPER_MASK,
                )
            {
                if let Some(ch) = keyval.to_unicode() {
                    if !ch.is_control() && !ch.is_whitespace() {
                        vs.set_visible_child_name("games");
                        ts.set_visible_child_name("search");
                        se.set_text(&ch.to_string());
                        se.grab_focus();
                        se.set_position(-1);
                        return glib::Propagation::Stop;
                    }
                }
            }

            glib::Propagation::Proceed
        });
        window.add_controller(key_ctrl);
    }

    {
        let win_for_hidden = window.downgrade();
        let cont_for_hidden = content_holder.borrow().downgrade();
        show_hidden_btn.connect_toggled(move |_| {
            if let (Some(w), Some(c)) = (win_for_hidden.upgrade(), cont_for_hidden.upgrade()) {
                render_library_from_cache_or_scan(&w, &c);
            }
        });
    }

    let app_clone = app.clone();
    let window_weak_add = window.downgrade();
    let container_weak_add = content_holder.borrow().downgrade();
    let stack_weak_add = view_stack.downgrade();

    add_btn.connect_clicked(move |_| {
        let Some(win_curr) = window_weak_add.upgrade() else {
            return;
        };
        let dialog = gtk4::FileDialog::builder()
            .title(tr("Select Executable (.exe)"))
            .modal(true)
            .build();

        let filter = gtk4::FileFilter::new();
        filter.set_name(Some(&tr("Windows Executable (*.exe)")));
        filter.add_pattern("*.exe");
        filter.add_pattern("*.EXE");
        filter.add_pattern("*.msi");
        filter.add_pattern("*.MSI");
        let filters = gio::ListStore::new::<gtk4::FileFilter>();
        filters.append(&filter);
        dialog.set_filters(Some(&filters));

        let app_inner = app_clone.clone();
        let win_for_install = window_weak_add.clone();
        let cont_for_install = container_weak_add.clone();
        let stack_for_install = stack_weak_add.clone();

        dialog.open(
            Some(&win_curr),
            gio::Cancellable::NONE,
            move |res| {
                if let Ok(file) = res {
                    if let Some(path) = file.path() {
                        let w_weak = win_for_install.clone();
                        let c_weak = cont_for_install.clone();
                        let s_weak = stack_for_install.clone();
                        present_install_window(
                            &app_inner,
                            path,
                            Some(Rc::new(move || {
                                if let Some(s) = s_weak.upgrade() {
                                    s.set_visible_child_name("games");
                                }
                                if let (Some(w), Some(c)) = (w_weak.upgrade(), c_weak.upgrade()) {
                                    rebuild_library_list(&w, &c);
                                }
                            })),
                        );
                    }
                }
            },
        );
    });

    window.present();
    rebuild_library_list(&window, &content_holder.borrow());
    check_and_prompt_pending_moves(&window, &content_holder.borrow());
}

fn render_library_from_cache_or_scan(
    parent_win: &adw::ApplicationWindow,
    container: &gtk4::Box,
) {
    let has_cache = LIBRARY_CACHE
        .lock()
        .ok()
        .map(|g| g.is_some())
        .unwrap_or(false);
    if has_cache {
        render_library_from_cache(parent_win, container);
    } else {
        rebuild_library_list(parent_win, container);
    }
}

fn rebuild_library_list(parent_win: &adw::ApplicationWindow, container: &gtk4::Box) {
    let gen = LIBRARY_SCAN_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    let has_cache = LIBRARY_CACHE
        .lock()
        .ok()
        .map(|g| g.is_some())
        .unwrap_or(false);

    if !has_cache {
        while let Some(child) = container.first_child() {
            container.remove(&child);
        }
        let loading_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(12)
            .halign(gtk4::Align::Center)
            .valign(gtk4::Align::Center)
            .vexpand(true)
            .build();
        let spinner = gtk4::Spinner::builder()
            .spinning(true)
            .width_request(28)
            .height_request(28)
            .build();
        let lbl = gtk4::Label::builder()
            .label(tr("Loading games..."))
            .css_classes(["dim-label"])
            .build();
        loading_box.append(&spinner);
        loading_box.append(&lbl);
        container.append(&loading_box);
    }

    let (tx, rx) = mpsc::channel::<LibraryCacheData>();
    std::thread::spawn(move || {
        let disks = discover_disks();
        let protons = discover_proton_tools();
        let games = discover_installed_games(&disks);
        let _ = tx.send(LibraryCacheData { protons, games });
    });

    let win_weak = parent_win.downgrade();
    let cont_weak = container.downgrade();
    glib::timeout_add_local(Duration::from_millis(30), move || {
        let Ok(data) = rx.try_recv() else {
            if win_weak.upgrade().is_none() || cont_weak.upgrade().is_none() {
                return glib::ControlFlow::Break;
            }
            return glib::ControlFlow::Continue;
        };

        if gen != LIBRARY_SCAN_GEN.load(Ordering::Relaxed) {
            return glib::ControlFlow::Break;
        }

        if let Ok(mut guard) = LIBRARY_CACHE.lock() {
            *guard = Some(data);
        }

        if let (Some(w), Some(c)) = (win_weak.upgrade(), cont_weak.upgrade()) {
            render_library_from_cache(&w, &c);
        }
        glib::ControlFlow::Break
    });
}

fn render_library_from_cache(parent_win: &adw::ApplicationWindow, container: &gtk4::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }

    let Some(cache) = LIBRARY_CACHE.lock().ok().and_then(|g| g.clone()) else {
        return;
    };

    let protons = cache.protons;
    let show_hidden = is_show_hidden_active(parent_win);
    let search_query = library_search_query(parent_win).trim().to_lowercase();
    let programs: Vec<DoorsGameConfig> = cache
        .games
        .into_iter()
        .filter(|p| show_hidden || !p.hidden)
        .filter(|p| {
            search_query.is_empty()
                || p.name.to_lowercase().contains(&search_query)
                || p.slug.to_lowercase().contains(&search_query)
        })
        .collect();

    if programs.is_empty() {
        let status = if !search_query.is_empty() {
            adw::StatusPage::builder()
                .icon_name("system-search-symbolic")
                .title(tr("No Games Found"))
                .vexpand(true)
                .build()
        } else {
            adw::StatusPage::builder()
                .icon_name("input-gaming-symbolic")
                .title(tr("No Games Yet"))
                .description(tr("Double-click any .exe file or use the + button to install."))
                .vexpand(true)
                .build()
        };
        container.append(&status);
        return;
    }

    let scrolled = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vexpand(true)
        .build();

    let clamp = adw::Clamp::builder()
        .maximum_size(800)
        .tightening_threshold(600)
        .margin_top(24)
        .margin_bottom(24)
        .margin_start(16)
        .margin_end(16)
        .build();

    let group = adw::PreferencesGroup::builder()
        .title(tr("Installed Games"))
        .build();

    for prog in programs {
        let row = gtk4::ListBoxRow::builder()
            .activatable(false)
            .selectable(false)
            .build();

        let outer_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(12)
            .margin_top(10)
            .margin_bottom(10)
            .margin_start(12)
            .margin_end(12)
            .build();

        // Game icon
        let img = if let Some(ref icon_path) = prog.icon_png {
            if let Ok(tex) = gdk4::Texture::from_filename(icon_path) {
                gtk4::Image::from_paintable(Some(&tex))
            } else {
                gtk4::Image::from_icon_name("input-gaming-symbolic")
            }
        } else {
            gtk4::Image::from_icon_name("input-gaming-symbolic")
        };
        img.set_pixel_size(52);
        img.set_valign(gtk4::Align::Center);
        outer_box.append(&img);

        // Middle column: Title + Proton line + Location/Disk line
        let text_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(2)
            .hexpand(true)
            .valign(gtk4::Align::Center)
            .build();

        let title_lbl = gtk4::Label::builder()
            .label(&prog.name)
            .xalign(0.0)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .css_classes(["heading"])
            .build();
        text_box.append(&title_lbl);

        let proton_line = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(5)
            .halign(gtk4::Align::Start)
            .build();
        let proton_ic = gtk4::Image::builder()
            .icon_name("application-x-addon-symbolic")
            .pixel_size(12)
            .css_classes(["dim-label"])
            .build();
        let proton_lbl = gtk4::Label::builder()
            .label(&prog.proton_name)
            .xalign(0.0)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .css_classes(["dim-label", "caption"])
            .build();
        proton_line.append(&proton_ic);
        proton_line.append(&proton_lbl);
        text_box.append(&proton_line);

        let path_str = prog.container_dir.display().to_string();
        let disk_line = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(5)
            .halign(gtk4::Align::Start)
            .build();
        let disk_ic = gtk4::Image::builder()
            .icon_name("drive-harddisk-symbolic")
            .pixel_size(12)
            .css_classes(["dim-label"])
            .build();
        let path_lbl = gtk4::Label::builder()
            .label(&path_str)
            .tooltip_text(&path_str)
            .xalign(0.0)
            .ellipsize(gtk4::pango::EllipsizeMode::Middle)
            .css_classes(["dim-label", "caption"])
            .build();
        disk_line.append(&disk_ic);
        disk_line.append(&path_lbl);
        text_box.append(&disk_line);

        outer_box.append(&text_box);

        // Right column: Run / Stop + Settings + Delete
        let suffix_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .valign(gtk4::Align::Center)
            .build();

        // Run / Stop button
        let run_btn = gtk4::Button::new();
        run_btn.set_valign(gtk4::Align::Center);
        run_btn.set_width_request(86);
        apply_run_button_state(&run_btn, running_game_state(&prog.container_dir));
        register_run_button(&prog.container_dir, &run_btn);

        let prog_run = prog.clone();
        let protons_run: Vec<ProtonTool> = protons.clone();
        run_btn.connect_clicked(move |_| {
            if running_game_state(&prog_run.container_dir).is_some() {
                request_stop_game(&prog_run.container_dir);
                return;
            }

            let cfg_path = prog_run.container_dir.join("doors.json");
            let latest_cfg = fs::read_to_string(&cfg_path)
                .ok()
                .and_then(|s| serde_json::from_str::<DoorsGameConfig>(&s).ok())
                .unwrap_or_else(|| prog_run.clone());

            let tool = protons_run
                .iter()
                .find(|t| {
                    t.name == latest_cfg.proton_name
                        || t.dir_path == latest_cfg.proton_dir
                        || t.name.trim_end_matches(" (Steam)") == latest_cfg.proton_name.trim_end_matches(" (Steam)")
                })
                .cloned()
                .or_else(|| protons_run.first().cloned());

            if let Some(t) = tool {
                launch_tracked_game(&t, &latest_cfg);
            }
        });

        // Settings gear button
        let settings_btn = gtk4::Button::from_icon_name("emblem-system-symbolic");
        settings_btn.add_css_class("flat");
        settings_btn.set_valign(gtk4::Align::Center);
        settings_btn.set_tooltip_text(Some(&tr("Settings")));

        let prog_settings = prog.clone();
        let parent_win_weak = parent_win.downgrade();
        let container_weak = container.downgrade();
        settings_btn.connect_clicked(move |_| {
            let Some(p_win) = parent_win_weak.upgrade() else {
                return;
            };
            let p_win_saved = parent_win_weak.clone();
            let c_box_saved = container_weak.clone();
            present_program_settings_window(
                &p_win,
                prog_settings.clone(),
                Rc::new(move || {
                    if let (Some(w), Some(c)) = (p_win_saved.upgrade(), c_box_saved.upgrade()) {
                        rebuild_library_list(&w, &c);
                    }
                }),
            );
        });

        // Delete button
        let del_btn = gtk4::Button::from_icon_name("user-trash-symbolic");
        del_btn.add_css_class("flat");
        del_btn.set_valign(gtk4::Align::Center);
        del_btn.set_tooltip_text(Some(&tr("Delete Game and Prefix")));

        let prog_del = prog.clone();
        let parent_win_del = parent_win.downgrade();
        let container_del = container.downgrade();
        del_btn.connect_clicked(move |_| {
            let Some(p_win) = parent_win_del.upgrade() else {
                return;
            };
            let card = gtk4::ListBox::builder()
                .selection_mode(gtk4::SelectionMode::None)
                .css_classes(["boxed-list"])
                .build();
            let row = adw::ActionRow::builder()
                .title(&prog_del.name)
                .subtitle(&prog_del.container_dir.display().to_string())
                .build();
            let game_icon = if let Some(ref icon_path) = prog_del.icon_png {
                if icon_path.exists() {
                    let img = gtk4::Image::from_file(icon_path);
                    img.set_pixel_size(32);
                    img
                } else {
                    let img = gtk4::Image::from_icon_name("application-x-executable-symbolic");
                    img.set_pixel_size(28);
                    img
                }
            } else {
                let img = gtk4::Image::from_icon_name("application-x-executable-symbolic");
                img.set_pixel_size(28);
                img
            };
            row.add_prefix(&game_icon);
            card.append(&row);

            let dialog = adw::AlertDialog::builder()
                .heading(&tr("Delete Game?"))
                .body(&tr("Are you sure you want to delete this game and its prefix?"))
                .extra_child(&card)
                .build();
            dialog.add_response("cancel", &tr("Cancel"));
            dialog.add_response("delete", &tr("Delete"));
            dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
            dialog.set_default_response(Some("cancel"));
            dialog.set_close_response("cancel");

            let prog = prog_del.clone();
            let parent_win = parent_win_del.clone();
            let container = container_del.clone();
            dialog.choose(&p_win, gio::Cancellable::NONE, move |response| {
                if response == "delete" {
                    let Some(w) = parent_win.upgrade() else {
                        return;
                    };
                    let p_done = parent_win.clone();
                    let c_done = container.clone();
                    present_delete_progress_dialog(
                        &w,
                        prog.clone(),
                        Rc::new(move || {
                            if let (Some(w), Some(c)) = (p_done.upgrade(), c_done.upgrade()) {
                                rebuild_library_list(&w, &c);
                            }
                        }),
                    );
                }
            });
        });

        suffix_box.append(&run_btn);
        suffix_box.append(&settings_btn);
        suffix_box.append(&del_btn);
        outer_box.append(&suffix_box);

        row.set_child(Some(&outer_box));
        group.add(&row);
    }

    clamp.set_child(Some(&group));
    scrolled.set_child(Some(&clamp));
    container.append(&scrolled);
}

fn build_protons_page(parent_win: &adw::ApplicationWindow, container: &gtk4::Box) {
    let scrolled = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vexpand(true)
        .build();

    let clamp = adw::Clamp::builder()
        .maximum_size(800)
        .tightening_threshold(600)
        .margin_top(24)
        .margin_bottom(24)
        .margin_start(16)
        .margin_end(16)
        .build();

    let group = adw::PreferencesGroup::builder()
        .title(tr("Compatibility Tools"))
        .description(tr("Automatic latest release management for gaming Proton runners."))
        .build();

    let mut row_widgets: Vec<(
        ManagedProton,
        glib::WeakRef<adw::ActionRow>,
        glib::WeakRef<gtk4::Button>,
        glib::WeakRef<gtk4::Spinner>,
        glib::WeakRef<gtk4::Label>,
    )> = Vec::new();

    for runner in ManagedProton::ALL {
        let row = adw::ActionRow::builder()
            .title(runner.display_name())
            .subtitle(tr("Checking..."))
            .tooltip_text(&runner.description())
            .build();

        let icon = gtk4::Image::from_icon_name("application-x-addon-symbolic");
        icon.set_pixel_size(32);
        row.add_prefix(&icon);

        let suffix_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        suffix_box.set_valign(gtk4::Align::Center);

        let status_label = gtk4::Label::builder()
            .visible(false)
            .css_classes(["dim-label", "caption"])
            .build();

        let spinner = gtk4::Spinner::builder()
            .visible(false)
            .build();

        let action_btn = gtk4::Button::builder()
            .label(tr("Checking..."))
            .sensitive(false)
            .valign(gtk4::Align::Center)
            .width_request(86)
            .build();

        suffix_box.append(&status_label);
        suffix_box.append(&spinner);
        suffix_box.append(&action_btn);
        row.add_suffix(&suffix_box);

        let row_weak = row.downgrade();
        let btn_weak = action_btn.downgrade();
        let spinner_weak = spinner.downgrade();
        let label_weak = status_label.downgrade();

        row_widgets.push((
            runner,
            row_weak.clone(),
            btn_weak.clone(),
            spinner_weak.clone(),
            label_weak.clone(),
        ));

        let refresh_row = {
            let row_weak = row_weak.clone();
            let btn_weak = btn_weak.clone();
            let spinner_weak = spinner_weak.clone();
            let label_weak = label_weak.clone();
            Rc::new(move || {
                let (tx, rx) = mpsc::channel::<(Option<String>, Option<String>)>();
                std::thread::spawn(move || {
                    let installed_ver = runner.installed_version().map(|(v, _)| v);
                    let steam_ver = if installed_ver.is_none() {
                        crate::proton::discover_proton_tools()
                            .into_iter()
                            .find(|t| runner.matches_folder_name(&t.name) && t.name.contains("(Steam)"))
                            .map(|t| t.name)
                    } else {
                        None
                    };
                    let _ = tx.send((installed_ver, steam_ver));
                });

                let row_w = row_weak.clone();
                let btn_w = btn_weak.clone();
                let spin_w = spinner_weak.clone();
                let lbl_w = label_weak.clone();
                glib::timeout_add_local(Duration::from_millis(30), move || {
                    let Ok((installed_ver, steam_ver)) = rx.try_recv() else {
                        if row_w.upgrade().is_none() {
                            return glib::ControlFlow::Break;
                        }
                        return glib::ControlFlow::Continue;
                    };
                    if let (Some(r), Some(b), Some(s), Some(l)) = (
                        row_w.upgrade(),
                        btn_w.upgrade(),
                        spin_w.upgrade(),
                        lbl_w.upgrade(),
                    ) {
                        apply_proton_row_state(&r, &b, &s, &l, installed_ver, steam_ver);
                    }
                    glib::ControlFlow::Break
                });
            })
        };

        let parent_win_del = parent_win.downgrade();
        let refresh_for_click = refresh_row.clone();
        action_btn.connect_clicked(move |btn| {
            if let Some((ver, _)) = runner.installed_version() {
                let Some(p_win) = parent_win_del.upgrade() else {
                    return;
                };
                let dialog = adw::AlertDialog::builder()
                    .heading(tr("Delete Proton?"))
                    .body(&format!(
                        "{} ({} — {})",
                        tr("Are you sure you want to delete this Proton runner?"),
                        runner.display_name(),
                        ver
                    ))
                    .build();

                dialog.add_response("cancel", &tr("Cancel"));
                dialog.add_response("delete", &tr("Delete"));
                dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
                dialog.set_default_response(Some("cancel"));
                dialog.set_close_response("cancel");

                let refresh_del = refresh_for_click.clone();
                dialog.choose(&p_win, gio::Cancellable::NONE, move |resp| {
                    if resp == "delete" {
                        let _ = runner.delete_installed();
                        refresh_del();
                    }
                });
            } else {
                btn.set_sensitive(false);
                if let Some(spin) = spinner_weak.upgrade() {
                    spin.set_visible(true);
                    spin.start();
                }
                if let Some(lbl) = label_weak.upgrade() {
                    lbl.set_visible(true);
                    lbl.set_text(&tr("Starting..."));
                }

                let (tx, rx) = mpsc::channel::<ProtonInstallMessage>();
                let runner_thread = runner;

                std::thread::spawn(move || {
                    let tx_progress = tx.clone();
                    let res = runner_thread.install_latest(move |_frac, msg| {
                        let _ = tx_progress.send(ProtonInstallMessage::Progress(0.0, msg.to_string()));
                    });
                    match res {
                        Ok(new_ver) => {
                            let _ = tx.send(ProtonInstallMessage::Finished(Ok(new_ver)));
                        }
                        Err(err) => {
                            let _ = tx.send(ProtonInstallMessage::Finished(Err(err.to_string())));
                        }
                    }
                });

                let refresh_after_install = refresh_for_click.clone();
                let label_ui = label_weak.clone();
                let btn_ui = btn_weak.clone();
                let spin_ui = spinner_weak.clone();

                glib::timeout_add_local(Duration::from_millis(100), move || {
                    while let Ok(msg) = rx.try_recv() {
                        match msg {
                            ProtonInstallMessage::Progress(_frac, text) => {
                                if let Some(lbl) = label_ui.upgrade() {
                                    lbl.set_text(&text);
                                }
                            }
                            ProtonInstallMessage::Finished(Ok(_new_ver)) => {
                                refresh_after_install();
                                return glib::ControlFlow::Break;
                            }
                            ProtonInstallMessage::Finished(Err(err)) => {
                                if let Some(lbl) = label_ui.upgrade() {
                                    lbl.set_text(&format!("{}: {}", tr("Error:"), err));
                                }
                                if let Some(b) = btn_ui.upgrade() {
                                    b.set_sensitive(true);
                                }
                                if let Some(s) = spin_ui.upgrade() {
                                    s.stop();
                                    s.set_visible(false);
                                }
                                return glib::ControlFlow::Break;
                            }
                        }
                    }
                    glib::ControlFlow::Continue
                });
            }
        });

        group.add(&row);
    }

    // Single background thread discovers all Steam/installed Proton tools once on startup
    {
        let (tx, rx) = mpsc::channel::<Vec<(Option<String>, Option<String>)>>();
        std::thread::spawn(move || {
            let discovered = crate::proton::discover_proton_tools();
            let states: Vec<(Option<String>, Option<String>)> = ManagedProton::ALL
                .iter()
                .map(|runner| {
                    let installed_ver = runner.installed_version().map(|(v, _)| v);
                    let steam_ver = if installed_ver.is_none() {
                        discovered
                            .iter()
                            .find(|t| {
                                runner.matches_folder_name(&t.name) && t.name.contains("(Steam)")
                            })
                            .map(|t| t.name.clone())
                    } else {
                        None
                    };
                    (installed_ver, steam_ver)
                })
                .collect();
            let _ = tx.send(states);
        });

        glib::timeout_add_local(Duration::from_millis(30), move || {
            let Ok(states) = rx.try_recv() else {
                if row_widgets.iter().all(|(_, r, _, _, _)| r.upgrade().is_none()) {
                    return glib::ControlFlow::Break;
                }
                return glib::ControlFlow::Continue;
            };

            for ((_, r_w, b_w, s_w, l_w), (installed_ver, steam_ver)) in
                row_widgets.iter().zip(states.into_iter())
            {
                if let (Some(r), Some(b), Some(s), Some(l)) = (
                    r_w.upgrade(),
                    b_w.upgrade(),
                    s_w.upgrade(),
                    l_w.upgrade(),
                ) {
                    apply_proton_row_state(&r, &b, &s, &l, installed_ver, steam_ver);
                }
            }
            glib::ControlFlow::Break
        });
    }

    clamp.set_child(Some(&group));
    scrolled.set_child(Some(&clamp));
    container.append(&scrolled);
}

fn apply_proton_row_state(
    row: &adw::ActionRow,
    btn: &gtk4::Button,
    spin: &gtk4::Spinner,
    lbl: &gtk4::Label,
    installed_ver: Option<String>,
    steam_ver: Option<String>,
) {
    spin.stop();
    spin.set_visible(false);
    lbl.set_visible(false);
    btn.set_sensitive(true);

    if let Some(ver) = installed_ver {
        row.set_subtitle(&format!("{}: {}", tr("Installed:"), ver));
        btn.set_label(&tr("Delete"));
        btn.remove_css_class("suggested-action");
        btn.add_css_class("destructive-action");
    } else {
        if let Some(s_name) = steam_ver {
            let clean_steam_name = s_name.trim_end_matches(" (Steam)");
            row.set_subtitle(&format!(
                "{} ({})",
                tr("Already installed in Steam"),
                clean_steam_name
            ));
        } else {
            row.set_subtitle(&tr("Not installed"));
        }
        btn.set_label(&tr("Install"));
        btn.remove_css_class("destructive-action");
        btn.add_css_class("suggested-action");
    }
}

/// Subtle accent dot indicating that a tunable setting differs from its default.
fn make_modified_dot() -> gtk4::Label {
    let dot = gtk4::Label::new(Some("●"));
    dot.add_css_class("accent");
    dot.add_css_class("caption");
    dot.set_valign(gtk4::Align::Center);
    dot.set_margin_end(2);
    dot.set_visible(false);
    dot.set_tooltip_text(Some(&tr("Modified from default")));
    dot
}

/// Per-program Settings Window opened via the gear button.
fn present_program_settings_window(
    parent: &adw::ApplicationWindow,
    initial_cfg: DoorsGameConfig,
    on_saved: Rc<dyn Fn()>,
) {
    let cfg_file = initial_cfg.container_dir.join("doors.json");
    let loaded_cfg = fs::read_to_string(&cfg_file)
        .ok()
        .and_then(|s| serde_json::from_str::<DoorsGameConfig>(&s).ok())
        .unwrap_or(initial_cfg);

    let cfg_state = Rc::new(RefCell::new(loaded_cfg.clone()));
    let protons = discover_proton_tools();

    let win = adw::Window::builder()
        .transient_for(parent)
        .modal(true)
        .title(format!("{} — {}", loaded_cfg.name, tr("Settings")))
        .default_width(560)
        .default_height(640)
        .build();

    let toolbar_view = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    let window_title = adw::WindowTitle::new(
        &format!("{} — {}", loaded_cfg.name, tr("Settings")),
        &tr("Default"),
    );
    header.set_title_widget(Some(&window_title));

    let reset_defaults_btn = gtk4::Button::from_icon_name("edit-undo-symbolic");
    reset_defaults_btn.add_css_class("flat");
    reset_defaults_btn.set_valign(gtk4::Align::Center);
    reset_defaults_btn.set_tooltip_text(Some(&tr("Reset settings to defaults")));
    header.pack_start(&reset_defaults_btn);
    toolbar_view.add_top_bar(&header);

    let scrolled = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vexpand(true)
        .build();

    let clamp = adw::Clamp::builder()
        .maximum_size(520)
        .margin_top(16)
        .margin_bottom(24)
        .margin_start(16)
        .margin_end(16)
        .build();

    let content_box = gtk4::Box::new(gtk4::Orientation::Vertical, 20);

    // --- Group 1: Runner & Launch ---
    let runner_group = adw::PreferencesGroup::builder()
        .title(tr("Runner & Launch"))
        .build();

    // Game Title EntryRow
    let name_row = adw::EntryRow::builder()
        .title(tr("Game Title"))
        .text(&loaded_cfg.name)
        .show_apply_button(true)
        .build();
    let name_icon = gtk4::Image::from_icon_name("document-edit-symbolic");
    name_row.add_prefix(&name_icon);

    // Game Icon ActionRow
    let icon_row = adw::ActionRow::builder()
        .title(tr("Game Icon"))
        .subtitle(tr("Choose a custom icon (.png, .jpg, .svg, .ico, .exe)."))
        .build();
    let icon_preview = gtk4::Image::new();
    icon_preview.set_pixel_size(32);
    if let Some(ref icon_path) = loaded_cfg.icon_png {
        if let Ok(tex) = gdk4::Texture::from_filename(icon_path) {
            icon_preview.set_paintable(Some(&tex));
        } else {
            icon_preview.set_icon_name(Some("application-x-executable-symbolic"));
        }
    } else {
        icon_preview.set_icon_name(Some("application-x-executable-symbolic"));
    }
    icon_row.add_prefix(&icon_preview);
    let change_icon_btn = gtk4::Button::with_label(&tr("Change"));
    change_icon_btn.set_valign(gtk4::Align::Center);
    icon_row.add_suffix(&change_icon_btn);

    // Folder Name EntryRow
    let initial_folder_name = loaded_cfg
        .container_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let folder_row = adw::EntryRow::builder()
        .title(tr("Folder Name"))
        .text(&initial_folder_name)
        .show_apply_button(true)
        .build();
    let folder_icon = gtk4::Image::from_icon_name("folder-symbolic");
    folder_row.add_prefix(&folder_icon);

    // Desktop Shortcut SwitchRow
    let is_desktop_active = loaded_cfg.desktop_shortcut
        || crate::desktop::has_desktop_folder_shortcut(&loaded_cfg);
    let desktop_shortcut_row = adw::SwitchRow::builder()
        .title(tr("Desktop Shortcut"))
        .active(is_desktop_active)
        .build();
    let desktop_icon = gtk4::Image::from_icon_name("video-display-symbolic");
    desktop_shortcut_row.add_prefix(&desktop_icon);

    // Hide Game SwitchRow
    let hide_game_row = adw::SwitchRow::builder()
        .title(tr("Hide Game"))
        .subtitle(tr("Hide this game from the library and remove its application menu shortcut."))
        .active(loaded_cfg.hidden)
        .build();
    let hide_icon = gtk4::Image::from_icon_name("view-conceal-symbolic");
    hide_game_row.add_prefix(&hide_icon);

    // Proton selector
    let proton_strings: Vec<String> = if protons.is_empty() {
        vec![loaded_cfg.proton_name.clone()]
    } else {
        protons.iter().map(|p| p.name.clone()).collect()
    };
    let proton_refs: Vec<&str> = proton_strings.iter().map(|s| s.as_str()).collect();
    let proton_model = gtk4::StringList::new(&proton_refs);
    let proton_row = adw::ComboRow::builder()
        .title(tr("Proton"))
        .model(&proton_model)
        .build();
    let proton_icon = gtk4::Image::from_icon_name("application-x-addon-symbolic");
    proton_row.add_prefix(&proton_icon);

    if let Some(idx) = protons
        .iter()
        .position(|p| {
            p.name == loaded_cfg.proton_name
                || p.dir_path == loaded_cfg.proton_dir
                || p.name.trim_end_matches(" (Steam)") == loaded_cfg.proton_name.trim_end_matches(" (Steam)")
        })
    {
        proton_row.set_selected(idx as u32);
    }

    // Steam Linux Runtime (SLR) row
    let steam_installed = crate::proton::is_steam_installed();
    let slr_path = crate::proton::detect_steam_linux_runtime();
    let slr_can_enable = steam_installed && slr_path.is_some();

    let slr_subtitle = if !steam_installed {
        tr("Steam is not installed on the system.")
    } else if slr_path.is_none() {
        tr("Steam Linux Runtime (Sniper) is not installed in Steam.")
    } else {
        tr("Run Proton inside Valve's isolated container environment.")
    };

    let slr_row = adw::ActionRow::builder()
        .title("Steam Linux Runtime")
        .subtitle(&slr_subtitle)
        .build();

    let slr_icon = gtk4::Image::from_icon_name("package-x-generic-symbolic");
    slr_row.add_prefix(&slr_icon);

    let slr_dot = make_modified_dot();
    let slr_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.steam_runtime && slr_can_enable)
        .sensitive(slr_can_enable)
        .build();
    slr_row.add_suffix(&slr_dot);
    slr_row.add_suffix(&slr_switch);
    slr_row.set_activatable_widget(Some(&slr_switch));

    if !steam_installed {
        let warn_icon = gtk4::Image::from_icon_name("dialog-warning-symbolic");
        warn_icon.set_tooltip_text(Some(&tr("Steam is not installed on the system")));
        slr_row.add_suffix(&warn_icon);
    } else if slr_path.is_none() {
        let warn_icon = gtk4::Image::from_icon_name("dialog-warning-symbolic");
        warn_icon.set_tooltip_text(Some(&tr("Steam Linux Runtime (Sniper) is not installed")));
        slr_row.add_suffix(&warn_icon);
    }

    // UMU Game Fixes ActionRow (one-way Check & Enable, or Enabled badge)
    let umu_already_enabled = loaded_cfg.umu && !loaded_cfg.umu_id.is_empty();
    let umu_row = adw::ActionRow::builder()
        .title(tr("Game Fixes (UMU Prefix)"))
        .subtitle(if umu_already_enabled {
            format!("{} ({})", tr("Enabled"), loaded_cfg.umu_id)
        } else {
            tr("Check the UMU database for automatic game fixes.")
        })
        .build();
    let umu_icon = gtk4::Image::from_icon_name("system-run-symbolic");
    umu_row.add_prefix(&umu_icon);

    let umu_ok_icon = gtk4::Image::from_icon_name("emblem-ok-symbolic");
    umu_ok_icon.add_css_class("success");
    umu_ok_icon.set_valign(gtk4::Align::Center);
    umu_ok_icon.set_tooltip_text(Some(&tr("Enabled")));
    umu_ok_icon.set_visible(umu_already_enabled);
    umu_row.add_suffix(&umu_ok_icon);

    let umu_check_btn = gtk4::Button::with_label(&tr("Check"));
    umu_check_btn.set_valign(gtk4::Align::Center);
    umu_check_btn.set_visible(!umu_already_enabled);
    umu_row.add_suffix(&umu_check_btn);

    // Main Executable (.exe) Selector Row
    let exe_subtitle = loaded_cfg
        .main_exe
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("program.exe")
        .to_string();
    let main_exe_row = adw::ActionRow::builder()
        .title(tr("Main Executable (.exe)"))
        .subtitle(&exe_subtitle)
        .build();
    let main_exe_icon = gtk4::Image::from_icon_name("application-x-executable-symbolic");
    main_exe_row.add_prefix(&main_exe_icon);

    let change_exe_btn = gtk4::Button::with_label(&tr("Change"));
    change_exe_btn.set_valign(gtk4::Align::Center);
    main_exe_row.add_suffix(&change_exe_btn);

    // Launch Arguments EntryRow
    let args_row = adw::EntryRow::builder()
        .title(tr("Launch Arguments"))
        .text(&loaded_cfg.launch_args)
        .build();
    let args_icon = gtk4::Image::from_icon_name("utilities-terminal-symbolic");
    args_row.add_prefix(&args_icon);
    let args_dot = make_modified_dot();
    args_row.add_suffix(&args_dot);

    // Synchronization Mode ComboRow
    let sync_labels = ["FSync", "NTSync", "ESync", &tr("Disabled")];
    let sync_model = gtk4::StringList::new(&sync_labels);
    let sync_row = adw::ComboRow::builder()
        .title(tr("Synchronization"))
        .subtitle(tr("Select Wine/Proton synchronization method."))
        .model(&sync_model)
        .build();
    let sync_idx = match loaded_cfg.sync_mode {
        SyncMode::Fsync => 0,
        SyncMode::Ntsync => 1,
        SyncMode::Esync => 2,
        SyncMode::None => 3,
    };
    sync_row.set_selected(sync_idx);
    let sync_dot = make_modified_dot();
    sync_row.add_suffix(&sync_dot);

    runner_group.add(&icon_row);
    runner_group.add(&name_row);
    runner_group.add(&folder_row);
    runner_group.add(&desktop_shortcut_row);
    runner_group.add(&hide_game_row);
    runner_group.add(&proton_row);
    runner_group.add(&slr_row);
    runner_group.add(&umu_row);
    runner_group.add(&main_exe_row);
    runner_group.add(&args_row);
    runner_group.add(&sync_row);
    content_box.append(&runner_group);

    // --- Group 2: Display & Performance ---
    let perf_group = adw::PreferencesGroup::builder()
        .title(tr("Display & Performance"))
        .build();

    // Native Wayland row
    let wayland_row = adw::ActionRow::builder()
        .title(tr("Native Wayland"))
        .subtitle(tr("Force running directly on Wayland instead of Xwayland."))
        .build();
    let wayland_dot = make_modified_dot();
    let wayland_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.wayland)
        .build();
    wayland_row.add_suffix(&wayland_dot);
    wayland_row.add_suffix(&wayland_switch);
    wayland_row.set_activatable_widget(Some(&wayland_switch));

    // High Dynamic Range (HDR) row
    let hdr_row = adw::ActionRow::builder()
        .title(tr("High Dynamic Range"))
        .subtitle(tr("Expose HDR using DXVK. Requires native Wayland or Gamescope. Older NVIDIA drivers also need HdrWsi and ENABLE_HDR_WSI=1."))
        .build();
    let hdr_dot = make_modified_dot();
    let hdr_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.hdr)
        .build();
    hdr_row.add_suffix(&hdr_dot);
    hdr_row.add_suffix(&hdr_switch);
    hdr_row.set_activatable_widget(Some(&hdr_switch));

    // Discrete GPU row
    let dgpu_row = adw::ActionRow::builder()
        .title(tr("Use Discrete GPU"))
        .subtitle(tr("Prefer dedicated NVIDIA/AMD graphics card over integrated GPU."))
        .build();
    let dgpu_dot = make_modified_dot();
    let dgpu_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.discrete_gpu)
        .build();
    dgpu_row.add_suffix(&dgpu_dot);
    dgpu_row.add_suffix(&dgpu_switch);
    dgpu_row.set_activatable_widget(Some(&dgpu_switch));

    // NVIDIA DLSS / NVAPI row with gear button and switch
    let nvapi_row = adw::ActionRow::builder()
        .title(tr("NVIDIA DLSS / NVAPI"))
        .subtitle(tr("Enable NVAPI, DLSS, and Reflex support (PROTON_ENABLE_NVAPI=1)."))
        .build();

    let nvapi_dot = make_modified_dot();
    let nvapi_gear_btn = gtk4::MenuButton::builder()
        .icon_name("emblem-system-symbolic")
        .valign(gtk4::Align::Center)
        .build();
    nvapi_gear_btn.add_css_class("flat");

    let nvapi_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.nvapi)
        .build();

    nvapi_row.add_suffix(&nvapi_dot);
    nvapi_row.add_suffix(&nvapi_gear_btn);
    nvapi_row.add_suffix(&nvapi_switch);
    nvapi_row.set_activatable_widget(Some(&nvapi_switch));

    // AMD FSR row with gear button and switch
    let fsr_row = adw::ActionRow::builder()
        .title(tr("AMD FidelityFX Super Resolution (FSR)"))
        .subtitle(tr("Enable fullscreen FSR upscaling in supported Proton builds."))
        .build();

    let fsr_dot = make_modified_dot();
    let fsr_gear_btn = gtk4::MenuButton::builder()
        .icon_name("emblem-system-symbolic")
        .valign(gtk4::Align::Center)
        .build();
    fsr_gear_btn.add_css_class("flat");

    let fsr_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.fsr)
        .build();

    fsr_row.add_suffix(&fsr_dot);
    fsr_row.add_suffix(&fsr_gear_btn);
    fsr_row.add_suffix(&fsr_switch);
    fsr_row.set_activatable_widget(Some(&fsr_switch));

    // FSR 4 Upgrade standalone row
    let fsr4_row = adw::ActionRow::builder()
        .title(tr("FSR 4 Upgrade"))
        .subtitle(tr("Force FSR 4 upgrade in supported games and Proton builds."))
        .build();

    let fsr4_dot = make_modified_dot();
    let fsr4_warn_icon = gtk4::Image::from_icon_name("dialog-warning-symbolic");
    fsr4_warn_icon.set_tooltip_text(Some(&tr("FSR 4 officially requires an AMD Radeon RX 6000 series or newer GPU (RDNA 2+). Older AMD, NVIDIA, or Intel GPUs are not officially supported.")));
    fsr4_warn_icon.set_valign(gtk4::Align::Center);
    fsr4_warn_icon.set_visible(!has_fsr4_supported_gpu() && loaded_cfg.fsr4);

    let fsr4_gear_btn = gtk4::MenuButton::builder()
        .icon_name("emblem-system-symbolic")
        .valign(gtk4::Align::Center)
        .build();
    fsr4_gear_btn.add_css_class("flat");

    let fsr4_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.fsr4)
        .build();

    fsr4_row.add_suffix(&fsr4_dot);
    fsr4_row.add_suffix(&fsr4_warn_icon);
    fsr4_row.add_suffix(&fsr4_gear_btn);
    fsr4_row.add_suffix(&fsr4_switch);
    fsr4_row.set_activatable_widget(Some(&fsr4_switch));

    // Intel XeSS Upgrade row
    let xess_row = adw::ActionRow::builder()
        .title(tr("Intel XeSS Upgrade"))
        .subtitle(tr("Automatically upgrade bundled Intel XeSS DLLs in supported games and Proton builds."))
        .build();
    let xess_dot = make_modified_dot();
    let xess_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.xess_upgrade)
        .build();
    xess_row.add_suffix(&xess_dot);
    xess_row.add_suffix(&xess_switch);
    xess_row.set_activatable_widget(Some(&xess_switch));

    // Ray Tracing (DXR) row
    let rt_row = adw::ActionRow::builder()
        .title(tr("Ray Tracing (DXR)"))
        .subtitle(tr("Enable DirectX Raytracing support in supported DirectX 12 games."))
        .build();
    let rt_dot = make_modified_dot();
    let rt_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.ray_tracing)
        .build();
    rt_row.add_suffix(&rt_dot);
    rt_row.add_suffix(&rt_switch);
    rt_row.set_activatable_widget(Some(&rt_switch));

    // DXVK Async row
    let async_row = adw::ActionRow::builder()
        .title(tr("DXVK Async (Async Shaders)"))
        .subtitle(tr("Eliminate shader compilation stutter in DirectX 9/10/11 games using dxvk-gplasync."))
        .build();
    let async_dot = make_modified_dot();
    let async_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.dxvk_async)
        .build();
    async_row.add_suffix(&async_dot);
    async_row.add_suffix(&async_switch);
    async_row.set_activatable_widget(Some(&async_switch));

    // vkBasalt row
    let vkbasalt_installed = has_vkbasalt();
    let vkbasalt_row = adw::ActionRow::builder()
        .title("vkBasalt")
        .subtitle(tr("Enable Vulkan post-processing and sharpening layer."))
        .build();
    let vkbasalt_dot = make_modified_dot();
    let vkbasalt_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.vkbasalt && vkbasalt_installed)
        .sensitive(vkbasalt_installed)
        .build();
    vkbasalt_row.add_suffix(&vkbasalt_dot);
    vkbasalt_row.add_suffix(&vkbasalt_switch);
    vkbasalt_row.set_activatable_widget(Some(&vkbasalt_switch));
    if !vkbasalt_installed {
        let warn_icon = gtk4::Image::from_icon_name("dialog-warning-symbolic");
        warn_icon.set_tooltip_text(Some(&tr("vkBasalt is not installed on the system")));
        vkbasalt_row.add_suffix(&warn_icon);
    }

    // GameMode row (auto-enabled if installed on system)
    let gamemode_installed = has_host_binary("gamemoderun");
    let gamemode_row = adw::ActionRow::builder()
        .title("GameMode")
        .subtitle(tr("Optimize system performance on demand using Feral GameMode."))
        .build();
    let gamemode_dot = make_modified_dot();
    let gamemode_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.gamemode && gamemode_installed)
        .sensitive(gamemode_installed)
        .build();
    gamemode_row.add_suffix(&gamemode_dot);
    gamemode_row.add_suffix(&gamemode_switch);
    gamemode_row.set_activatable_widget(Some(&gamemode_switch));
    if !gamemode_installed {
        let warn_icon = gtk4::Image::from_icon_name("dialog-warning-symbolic");
        warn_icon.set_tooltip_text(Some(&tr("gamemode is not installed on the system")));
        gamemode_row.add_suffix(&warn_icon);
    }

    // MangoHud row (disabled by default even if installed)
    let mangohud_installed = has_host_binary("mangohud");
    let mangohud_row = adw::ActionRow::builder()
        .title("MangoHud")
        .subtitle(tr("Display FPS, temperatures, and frame timing overlay."))
        .build();
    let mangohud_dot = make_modified_dot();
    let mangohud_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.mangohud && mangohud_installed)
        .sensitive(mangohud_installed)
        .build();
    mangohud_row.add_suffix(&mangohud_dot);
    mangohud_row.add_suffix(&mangohud_switch);
    mangohud_row.set_activatable_widget(Some(&mangohud_switch));
    if !mangohud_installed {
        let warn_icon = gtk4::Image::from_icon_name("dialog-warning-symbolic");
        warn_icon.set_tooltip_text(Some(&tr("mangohud is not installed on the system")));
        mangohud_row.add_suffix(&warn_icon);
    }

    // DXVK HUD row (built-in, no dependencies)
    let dxvk_hud_row = adw::ActionRow::builder()
        .title(tr("DXVK HUD (Built-in FPS Overlay)"))
        .subtitle(tr("Display built-in DXVK frame rate and GPU load counter without third-party tools."))
        .build();
    let dxvk_hud_dot = make_modified_dot();
    let dxvk_hud_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.dxvk_hud)
        .build();
    dxvk_hud_row.add_suffix(&dxvk_hud_dot);
    dxvk_hud_row.add_suffix(&dxvk_hud_switch);
    dxvk_hud_row.set_activatable_widget(Some(&dxvk_hud_switch));

    // Gamescope row
    let gamescope_installed = has_host_binary("gamescope");
    let gamescope_row = adw::ActionRow::builder()
        .title("Gamescope")
        .subtitle(tr("Manage how games are displayed on screen using Gamescope."))
        .build();

    let gamescope_dot = make_modified_dot();
    let gs_gear_btn = gtk4::MenuButton::builder()
        .icon_name("emblem-system-symbolic")
        .valign(gtk4::Align::Center)
        .sensitive(gamescope_installed)
        .build();
    gs_gear_btn.add_css_class("flat");

    let gamescope_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.gamescope && gamescope_installed)
        .sensitive(gamescope_installed)
        .build();

    gamescope_row.add_suffix(&gamescope_dot);
    gamescope_row.add_suffix(&gs_gear_btn);
    gamescope_row.add_suffix(&gamescope_switch);
    gamescope_row.set_activatable_widget(Some(&gamescope_switch));
    if !gamescope_installed {
        let warn_icon = gtk4::Image::from_icon_name("dialog-warning-symbolic");
        warn_icon.set_tooltip_text(Some(&tr("gamescope is not installed on the system")));
        gamescope_row.add_suffix(&warn_icon);
    }

    perf_group.add(&wayland_row);
    perf_group.add(&hdr_row);
    perf_group.add(&dgpu_row);
    perf_group.add(&nvapi_row);
    perf_group.add(&fsr_row);
    perf_group.add(&fsr4_row);
    perf_group.add(&xess_row);
    perf_group.add(&rt_row);
    perf_group.add(&async_row);
    perf_group.add(&vkbasalt_row);
    perf_group.add(&gamemode_row);
    perf_group.add(&mangohud_row);
    perf_group.add(&dxvk_hud_row);
    perf_group.add(&gamescope_row);
    content_box.append(&perf_group);

    // --- Group 3: Prefix & Tools ---
    let tools_group = adw::PreferencesGroup::builder()
        .title(tr("Prefix & Tools"))
        .build();

    // Open Game Folder
    let open_folder_row = adw::ActionRow::builder()
        .title(tr("Open Game Folder"))
        .subtitle(tr("Browse game files and prefix directory in file manager."))
        .build();
    let open_folder_btn = gtk4::Button::with_label(&tr("Open"));
    open_folder_btn.set_valign(gtk4::Align::Center);
    open_folder_row.add_suffix(&open_folder_btn);

    // Move to Another Disk
    let move_disk_row = adw::ActionRow::builder()
        .title(tr("Move to Another Disk"))
        .subtitle(tr("Safely move this game and its prefix to another disk."))
        .build();
    let move_disk_btn = gtk4::Button::with_label(&tr("Move"));
    move_disk_btn.set_valign(gtk4::Align::Center);
    move_disk_row.add_suffix(&move_disk_btn);

    // Shader Cache (size + Clear)
    let shader_cache_row = adw::ActionRow::builder()
        .title(tr("Shader Cache"))
        .subtitle(tr("Calculating..."))
        .build();
    let clear_cache_btn = gtk4::Button::with_label(&tr("Clear"));
    clear_cache_btn.set_valign(gtk4::Align::Center);
    clear_cache_btn.set_sensitive(false);
    shader_cache_row.add_suffix(&clear_cache_btn);

    // Launch Logs (last-run.log + last-run-old.log)
    let logs_row = adw::ActionRow::builder()
        .title(tr("Launch Logs"))
        .subtitle(tr("View output from the latest two game sessions."))
        .build();
    let last_log_btn = gtk4::Button::with_label(&tr("Last Log"));
    last_log_btn.set_valign(gtk4::Align::Center);
    last_log_btn.set_sensitive(loaded_cfg.container_dir.join("last-run.log").is_file());
    let old_log_btn = gtk4::Button::with_label(&tr("Previous"));
    old_log_btn.set_valign(gtk4::Align::Center);
    old_log_btn.set_sensitive(loaded_cfg.container_dir.join("last-run-old.log").is_file());
    logs_row.add_suffix(&last_log_btn);
    logs_row.add_suffix(&old_log_btn);

    // Run .exe in Prefix (for patches, updates, redistributables)
    let run_in_pfx_row = adw::ActionRow::builder()
        .title(tr("Run .exe in Prefix"))
        .subtitle(tr("Run a patch, update, or redistributable installer inside this prefix."))
        .build();
    let run_in_pfx_btn = gtk4::Button::with_label(&tr("Select .exe"));
    run_in_pfx_btn.set_valign(gtk4::Align::Center);
    run_in_pfx_row.add_suffix(&run_in_pfx_btn);

    // Dependencies (Official Game Runtimes)
    let deps_row = adw::ActionRow::builder()
        .title(tr("Dependencies"))
        .subtitle(tr("Install Visual C++, DirectX, .NET, and other official game runtimes."))
        .activatable(true)
        .build();
    let deps_chevron = gtk4::Image::from_icon_name("go-next-symbolic");
    deps_row.add_suffix(&deps_chevron);

    // Wine Tools (winecfg & Winetricks)
    let wine_tools_row = adw::ActionRow::builder()
        .title(tr("Wine Tools"))
        .subtitle(tr("Open Wine configuration (winecfg) or Winetricks for this prefix."))
        .build();
    let winecfg_btn = gtk4::Button::with_label("winecfg");
    winecfg_btn.set_valign(gtk4::Align::Center);
    wine_tools_row.add_suffix(&winecfg_btn);

    let winetricks_installed = has_host_binary("winetricks");
    let winetricks_btn = gtk4::Button::with_label("Winetricks");
    winetricks_btn.set_valign(gtk4::Align::Center);
    winetricks_btn.set_sensitive(winetricks_installed);
    wine_tools_row.add_suffix(&winetricks_btn);

    // Reset Prefix
    let reset_pfx_row = adw::ActionRow::builder()
        .title(tr("Reset Prefix"))
        .subtitle(tr("Delete and recreate the Wine/Proton prefix (pfx) without touching game files."))
        .build();
    let reset_pfx_btn = gtk4::Button::with_label(&tr("Reset"));
    reset_pfx_btn.add_css_class("destructive-action");
    reset_pfx_btn.set_valign(gtk4::Align::Center);
    reset_pfx_row.add_suffix(&reset_pfx_btn);

    tools_group.add(&open_folder_row);
    tools_group.add(&move_disk_row);
    tools_group.add(&shader_cache_row);
    tools_group.add(&logs_row);
    tools_group.add(&run_in_pfx_row);
    tools_group.add(&deps_row);
    tools_group.add(&wine_tools_row);
    tools_group.add(&reset_pfx_row);
    content_box.append(&tools_group);

    clamp.set_child(Some(&content_box));
    scrolled.set_child(Some(&clamp));
    toolbar_view.set_content(Some(&scrolled));
    let main_page = adw::NavigationPage::builder()
        .title(format!("{} — {}", loaded_cfg.name, tr("Settings")))
        .tag("settings")
        .child(&toolbar_view)
        .build();
    let nav_view = adw::NavigationView::new();
    nav_view.add(&main_page);
    win.set_content(Some(&nav_view));

    let refresh_indicators: Rc<dyn Fn()> = {
        let cfg_state = cfg_state.clone();
        let slr_dot_w = slr_dot.downgrade();
        let args_dot_w = args_dot.downgrade();
        let sync_dot_w = sync_dot.downgrade();
        let wayland_dot_w = wayland_dot.downgrade();
        let hdr_dot_w = hdr_dot.downgrade();
        let dgpu_dot_w = dgpu_dot.downgrade();
        let nvapi_dot_w = nvapi_dot.downgrade();
        let fsr_dot_w = fsr_dot.downgrade();
        let fsr4_dot_w = fsr4_dot.downgrade();
        let xess_dot_w = xess_dot.downgrade();
        let rt_dot_w = rt_dot.downgrade();
        let async_dot_w = async_dot.downgrade();
        let vkbasalt_dot_w = vkbasalt_dot.downgrade();
        let gamemode_dot_w = gamemode_dot.downgrade();
        let mangohud_dot_w = mangohud_dot.downgrade();
        let dxvk_hud_dot_w = dxvk_hud_dot.downgrade();
        let gamescope_dot_w = gamescope_dot.downgrade();
        let nvapi_gear_w = nvapi_gear_btn.downgrade();
        let fsr_gear_w = fsr_gear_btn.downgrade();
        let fsr4_gear_w = fsr4_gear_btn.downgrade();
        let gs_gear_w = gs_gear_btn.downgrade();
        let window_title_w = window_title.downgrade();
        let reset_btn_w = reset_defaults_btn.downgrade();
        Rc::new(move || {
            let cfg = cfg_state.borrow();
            let def_sync = default_sync_mode();
            let set_dot = |w: &glib::WeakRef<gtk4::Label>, vis: bool| {
                if let Some(d) = w.upgrade() {
                    d.set_visible(vis);
                }
            };
            let set_accent = |w: &glib::WeakRef<gtk4::MenuButton>, active: bool| {
                if let Some(b) = w.upgrade() {
                    if active {
                        b.add_css_class("accent");
                    } else {
                        b.remove_css_class("accent");
                    }
                }
            };

            set_dot(&slr_dot_w, cfg.steam_runtime);
            set_dot(&args_dot_w, !cfg.launch_args.trim().is_empty());
            set_dot(&sync_dot_w, cfg.sync_mode != def_sync);
            set_dot(&wayland_dot_w, cfg.wayland);
            set_dot(&hdr_dot_w, cfg.hdr);
            set_dot(&dgpu_dot_w, !cfg.discrete_gpu);
            set_dot(&nvapi_dot_w, cfg.nvapi || cfg.is_dlss_sub_modified());
            set_dot(&fsr_dot_w, cfg.fsr || cfg.is_fsr_sub_modified());
            set_dot(&fsr4_dot_w, cfg.fsr4 || cfg.is_fsr4_sub_modified());
            set_dot(&xess_dot_w, cfg.xess_upgrade);
            set_dot(&rt_dot_w, cfg.ray_tracing);
            set_dot(&async_dot_w, cfg.dxvk_async);
            set_dot(&vkbasalt_dot_w, cfg.vkbasalt);
            set_dot(&gamemode_dot_w, gamemode_installed && !cfg.gamemode);
            set_dot(&mangohud_dot_w, cfg.mangohud);
            set_dot(&dxvk_hud_dot_w, cfg.dxvk_hud);
            set_dot(&gamescope_dot_w, cfg.gamescope || cfg.is_gamescope_sub_modified());

            set_accent(&nvapi_gear_w, cfg.is_dlss_sub_modified());
            set_accent(&fsr_gear_w, cfg.is_fsr_sub_modified());
            set_accent(&fsr4_gear_w, cfg.is_fsr4_sub_modified());
            set_accent(&gs_gear_w, cfg.is_gamescope_sub_modified());

            let count = cfg.count_modified_settings(gamemode_installed);
            if let Some(wt) = window_title_w.upgrade() {
                if count == 0 {
                    wt.set_subtitle(&tr("Default"));
                } else {
                    wt.set_subtitle(&format!("{} ({})", tr("Modified"), count));
                }
            }
            if let Some(btn) = reset_btn_w.upgrade() {
                btn.set_visible(count > 0);
            }
        })
    };

    // Helper closure to save config and update modified indicators
    let save_now = {
        let cfg_state = cfg_state.clone();
        let on_saved = on_saved.clone();
        let refresh = refresh_indicators.clone();
        Rc::new(move || {
            let cfg = cfg_state.borrow().clone();
            let _ = save_config_and_create_desktop_entry(&cfg);
            refresh();
            on_saved();
        })
    };

    let on_saved_pop: Rc<dyn Fn()> = {
        let refresh = refresh_indicators.clone();
        let on_saved = on_saved.clone();
        Rc::new(move || {
            refresh();
            on_saved();
        })
    };

    let attach_popovers = {
        let cfg_state = cfg_state.clone();
        let on_saved_pop = on_saved_pop.clone();
        let nvapi_gear_w = nvapi_gear_btn.downgrade();
        let fsr_gear_w = fsr_gear_btn.downgrade();
        let fsr4_gear_w = fsr4_gear_btn.downgrade();
        let gs_gear_w = gs_gear_btn.downgrade();
        Rc::new(move || {
            if let Some(b) = nvapi_gear_w.upgrade() {
                let pop = build_dlss_popover(cfg_state.clone(), on_saved_pop.clone());
                b.set_popover(Some(&pop));
            }
            if let Some(b) = fsr_gear_w.upgrade() {
                let pop = build_fsr_popover(cfg_state.clone(), on_saved_pop.clone());
                b.set_popover(Some(&pop));
            }
            if let Some(b) = fsr4_gear_w.upgrade() {
                let pop = build_fsr4_popover(cfg_state.clone(), on_saved_pop.clone());
                b.set_popover(Some(&pop));
            }
            if let Some(b) = gs_gear_w.upgrade() {
                let pop = build_gamescope_popover(cfg_state.clone(), on_saved_pop.clone());
                b.set_popover(Some(&pop));
            }
        })
    };

    attach_popovers();
    refresh_indicators();

    let resetting = Rc::new(Cell::new(false));
    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        let attach_popovers = attach_popovers.clone();
        let slr_w = slr_switch.downgrade();
        let args_w = args_row.downgrade();
        let sync_w = sync_row.downgrade();
        let wayland_w = wayland_switch.downgrade();
        let hdr_w = hdr_switch.downgrade();
        let dgpu_w = dgpu_switch.downgrade();
        let nvapi_w = nvapi_switch.downgrade();
        let fsr_w = fsr_switch.downgrade();
        let fsr4_w = fsr4_switch.downgrade();
        let fsr4_warn_w = fsr4_warn_icon.downgrade();
        let xess_w = xess_switch.downgrade();
        let rt_w = rt_switch.downgrade();
        let async_w = async_switch.downgrade();
        let vkbasalt_w = vkbasalt_switch.downgrade();
        let gamemode_w = gamemode_switch.downgrade();
        let mangohud_w = mangohud_switch.downgrade();
        let dxvk_hud_w = dxvk_hud_switch.downgrade();
        let gamescope_w = gamescope_switch.downgrade();
        let do_reset: Rc<dyn Fn()> = Rc::new(move || {
            resetting.set(true);
            cfg_state.borrow_mut().reset_tunable_settings_to_defaults();
            let def = cfg_state.borrow().clone();

            if let Some(sw) = slr_w.upgrade() {
                sw.set_active(def.steam_runtime && slr_can_enable);
            }
            if let Some(e) = args_w.upgrade() {
                e.set_text(&def.launch_args);
            }
            if let Some(r) = sync_w.upgrade() {
                let idx = match def.sync_mode {
                    SyncMode::Fsync => 0,
                    SyncMode::Ntsync => 1,
                    SyncMode::Esync => 2,
                    SyncMode::None => 3,
                };
                r.set_selected(idx);
            }
            if let Some(sw) = wayland_w.upgrade() {
                sw.set_active(def.wayland);
            }
            if let Some(sw) = hdr_w.upgrade() {
                sw.set_active(def.hdr);
            }
            if let Some(sw) = dgpu_w.upgrade() {
                sw.set_active(def.discrete_gpu);
            }
            if let Some(sw) = nvapi_w.upgrade() {
                sw.set_active(def.nvapi);
            }
            if let Some(sw) = fsr_w.upgrade() {
                sw.set_active(def.fsr);
            }
            if let Some(sw) = fsr4_w.upgrade() {
                sw.set_active(def.fsr4);
            }
            if let Some(w) = fsr4_warn_w.upgrade() {
                w.set_visible(false);
            }
            if let Some(sw) = xess_w.upgrade() {
                sw.set_active(def.xess_upgrade);
            }
            if let Some(sw) = rt_w.upgrade() {
                sw.set_active(def.ray_tracing);
            }
            if let Some(sw) = async_w.upgrade() {
                sw.set_active(def.dxvk_async);
            }
            if let Some(sw) = vkbasalt_w.upgrade() {
                sw.set_active(def.vkbasalt && vkbasalt_installed);
            }
            if let Some(sw) = gamemode_w.upgrade() {
                sw.set_active(default_gamemode() && gamemode_installed);
            }
            if let Some(sw) = mangohud_w.upgrade() {
                sw.set_active(def.mangohud && mangohud_installed);
            }
            if let Some(sw) = dxvk_hud_w.upgrade() {
                sw.set_active(def.dxvk_hud);
            }
            if let Some(sw) = gamescope_w.upgrade() {
                sw.set_active(def.gamescope && gamescope_installed);
            }

            attach_popovers();
            resetting.set(false);
            save_now();
        });

        let win_weak = win.downgrade();
        reset_defaults_btn.connect_clicked(move |_| {
            let Some(win_curr) = win_weak.upgrade() else {
                return;
            };
            let dialog = adw::AlertDialog::builder()
                .heading(&tr("Reset Settings?"))
                .body(&tr("Are you sure you want to reset all settings for this game to their defaults?"))
                .build();
            dialog.add_response("cancel", &tr("Cancel"));
            dialog.add_response("reset", &tr("Reset"));
            dialog.set_response_appearance("reset", adw::ResponseAppearance::Destructive);
            dialog.set_default_response(Some("cancel"));
            dialog.set_close_response("cancel");

            let do_reset_cb = do_reset.clone();
            dialog.choose(&win_curr, gio::Cancellable::NONE, move |resp| {
                if resp == "reset" {
                    do_reset_cb();
                }
            });
        });
    }

    // Change Main .exe button handler
    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        let main_exe_row_weak = main_exe_row.downgrade();
        let win_weak = win.downgrade();
        change_exe_btn.connect_clicked(move |_| {
            let Some(win_curr) = win_weak.upgrade() else {
                return;
            };
            let dialog = gtk4::FileDialog::builder()
                .title(tr("Select Executable (.exe)"))
                .modal(true)
                .build();

            let start_dir = cfg_state.borrow().container_dir.clone();
            if start_dir.is_dir() {
                dialog.set_initial_folder(Some(&gio::File::for_path(&start_dir)));
            }

            let filter = gtk4::FileFilter::new();
            filter.set_name(Some(&tr("Windows Executable (*.exe)")));
            filter.add_pattern("*.exe");
            filter.add_pattern("*.EXE");
            filter.add_pattern("*.msi");
            filter.add_pattern("*.MSI");
            let filters = gio::ListStore::new::<gtk4::FileFilter>();
            filters.append(&filter);
            dialog.set_filters(Some(&filters));

            let cfg_inner = cfg_state.clone();
            let save_inner = save_now.clone();
            let row_inner = main_exe_row_weak.clone();
            dialog.open(Some(&win_curr), gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res {
                    if let Some(new_exe) = file.path() {
                        let mut cfg = cfg_inner.borrow_mut();
                        cfg.main_exe = new_exe.clone();
                        let icon_png_path = cfg.container_dir.join("icon.png");
                        if extract_exe_icon_to_png(&new_exe, new_exe.parent(), &icon_png_path) {
                            cfg.icon_png = Some(icon_png_path);
                        }
                        if let Some(fname) = new_exe.file_name().and_then(|s| s.to_str()) {
                            if let Some(row) = row_inner.upgrade() {
                                row.set_subtitle(fname);
                            }
                        }
                        drop(cfg);
                        save_inner();
                    }
                }
            });
        });
    }

    // Open Program Folder handler
    {
        let cfg_state = cfg_state.clone();
        open_folder_btn.connect_clicked(move |_| {
            let folder = cfg_state.borrow().container_dir.clone();
            let _ = Command::new("xdg-open").arg(&folder).spawn();
        });
    }

    // UMU Game Fixes check handler
    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        let win_weak = win.downgrade();
        let row_weak = umu_row.downgrade();
        let btn_weak = umu_check_btn.downgrade();
        let ok_weak = umu_ok_icon.downgrade();

        umu_check_btn.connect_clicked(move |btn| {
            let Some(win_curr) = win_weak.upgrade() else {
                return;
            };
            btn.set_sensitive(false);
            let snap = cfg_state.borrow().clone();

            // Immediately show a GNOME loading sheet with a pulsing progress bar
            let loading_dlg = adw::Dialog::builder()
                .title(tr("Game Fixes (UMU Prefix)"))
                .content_width(380)
                .can_close(false)
                .build();
            let l_toolbar = adw::ToolbarView::new();
            let l_header = adw::HeaderBar::builder()
                .show_start_title_buttons(false)
                .show_end_title_buttons(false)
                .build();
            l_toolbar.add_top_bar(&l_header);

            let l_box = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Vertical)
                .spacing(12)
                .margin_top(16)
                .margin_bottom(24)
                .margin_start(20)
                .margin_end(20)
                .build();
            let l_bar = gtk4::ProgressBar::new();
            l_bar.pulse();
            let l_lbl = gtk4::Label::builder()
                .label(tr("Checking UMU database..."))
                .xalign(0.0)
                .css_classes(["dim-label", "caption"])
                .build();
            l_box.append(&l_bar);
            l_box.append(&l_lbl);
            l_toolbar.set_content(Some(&l_box));
            loading_dlg.set_child(Some(&l_toolbar));
            loading_dlg.present(Some(&win_curr));

            let (tx, rx) = mpsc::channel::<Vec<(String, String, String, Option<PathBuf>)>>();

            let snap_bg = snap.clone();
            std::thread::spawn(move || {
                let matches: Vec<(String, String, String, Option<PathBuf>)> =
                    if !snap_bg.umu_id.is_empty() {
                        vec![(
                            snap_bg.name.clone(),
                            snap_bg.umu_id.clone(),
                            snap_bg.umu_store.clone(),
                            snap_bg.icon_png.clone(),
                        )]
                    } else {
                        crate::detector::lookup_all_umu_for_installed_game(&snap_bg)
                            .into_iter()
                            .map(|(m, ic)| (m.title, m.umu_id, m.store, ic))
                            .collect()
                    };
                let _ = tx.send(matches);
            });

            let cfg_state = cfg_state.clone();
            let save_now = save_now.clone();
            let win_weak = win_weak.clone();
            let row_weak = row_weak.clone();
            let btn_weak = btn_weak.clone();
            let ok_weak = ok_weak.clone();
            let loading_weak = loading_dlg.downgrade();
            let l_bar_weak = l_bar.downgrade();

            glib::timeout_add_local(Duration::from_millis(60), move || {
                let Ok(matches) = rx.try_recv() else {
                    if let Some(bar) = l_bar_weak.upgrade() {
                        bar.pulse();
                    }
                    if win_weak.upgrade().is_none() {
                        return glib::ControlFlow::Break;
                    }
                    return glib::ControlFlow::Continue;
                };

                if let Some(ld) = loading_weak.upgrade() {
                    ld.force_close();
                }
                if let Some(b) = btn_weak.upgrade() {
                    b.set_sensitive(true);
                }
                let Some(win_curr) = win_weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };

                let build_umu_item_icon = |icon_opt: Option<&Path>| -> gtk4::Image {
                    if let Some(ic_path) = icon_opt {
                        if let Ok(tex) = gdk4::Texture::from_filename(ic_path) {
                            let img = gtk4::Image::from_paintable(Some(&tex));
                            img.set_pixel_size(32);
                            return img;
                        }
                        if let Some(png_bytes) = extract_exe_icon_png_bytes(ic_path, None) {
                            let gbytes = glib::Bytes::from_owned(png_bytes);
                            if let Ok(tex) = gdk4::Texture::from_bytes(&gbytes) {
                                let img = gtk4::Image::from_paintable(Some(&tex));
                                img.set_pixel_size(32);
                                return img;
                            }
                        }
                    }
                    let fallback = gtk4::Image::from_icon_name("system-run-symbolic");
                    fallback.set_pixel_size(24);
                    fallback
                };

                let apply_umu = {
                    let cfg_state = cfg_state.clone();
                    let save_now = save_now.clone();
                    let row_weak = row_weak.clone();
                    let btn_weak = btn_weak.clone();
                    let ok_weak = ok_weak.clone();
                    Rc::new(move |umu_id: String, umu_store: String| {
                        {
                            let mut c = cfg_state.borrow_mut();
                            c.umu = true;
                            c.umu_id = umu_id.clone();
                            c.umu_store = umu_store;
                        }
                        save_now();
                        if let Some(r) = row_weak.upgrade() {
                            r.set_subtitle(&format!("{} ({})", tr("Enabled"), umu_id));
                        }
                        if let Some(b) = btn_weak.upgrade() {
                            b.set_visible(false);
                        }
                        if let Some(ic) = ok_weak.upgrade() {
                            ic.set_visible(true);
                        }
                    })
                };

                if matches.len() == 1 {
                    let (title, umu_id, umu_store, icon_opt) = matches.into_iter().next().unwrap();
                    let card = gtk4::ListBox::builder()
                        .selection_mode(gtk4::SelectionMode::None)
                        .css_classes(["boxed-list"])
                        .build();
                    let row = adw::ActionRow::builder()
                        .title(&title)
                        .subtitle(&umu_id)
                        .build();
                    let game_icon =
                        build_umu_item_icon(icon_opt.as_deref().or(snap.icon_png.as_deref()));
                    row.add_prefix(&game_icon);
                    let fix_icon = gtk4::Image::from_icon_name("system-run-symbolic");
                    fix_icon.set_pixel_size(20);
                    fix_icon.add_css_class("dim-label");
                    row.add_suffix(&fix_icon);
                    card.append(&row);

                    let dialog = adw::AlertDialog::builder()
                        .heading(&tr("Game Fixes Found"))
                        .body(&tr("Enable automatic UMU game fixes for this game?"))
                        .extra_child(&card)
                        .build();
                    dialog.add_response("cancel", &tr("Cancel"));
                    dialog.add_response("enable", &tr("Enable"));
                    dialog.set_response_appearance("enable", adw::ResponseAppearance::Suggested);
                    dialog.set_default_response(Some("enable"));
                    dialog.set_close_response("cancel");

                    dialog.choose(&win_curr, gio::Cancellable::NONE, move |resp| {
                        if resp == "enable" {
                            apply_umu(umu_id, umu_store);
                        }
                    });
                } else if matches.len() >= 2 {
                    let dialog = adw::Dialog::builder()
                        .title(tr("Game Fixes Found"))
                        .content_width(420)
                        .build();

                    let toolbar = adw::ToolbarView::new();
                    let header = adw::HeaderBar::builder()
                        .show_start_title_buttons(false)
                        .show_end_title_buttons(false)
                        .build();

                    let cancel_btn = gtk4::Button::with_label(&tr("Cancel"));
                    let enable_btn = gtk4::Button::with_label(&tr("Enable"));
                    enable_btn.add_css_class("suggested-action");
                    header.pack_start(&cancel_btn);
                    header.pack_end(&enable_btn);
                    toolbar.add_top_bar(&header);

                    let content = gtk4::Box::builder()
                        .orientation(gtk4::Orientation::Vertical)
                        .spacing(16)
                        .margin_top(12)
                        .margin_bottom(24)
                        .margin_start(18)
                        .margin_end(18)
                        .build();

                    let prompt_lbl = gtk4::Label::builder()
                        .label(tr(
                            "Multiple UMU game fixes were found. Which one should be enabled?",
                        ))
                        .wrap(true)
                        .xalign(0.0)
                        .css_classes(["dim-label"])
                        .build();
                    content.append(&prompt_lbl);

                    let group = adw::PreferencesGroup::new();
                    let selected_idx = Rc::new(Cell::new(0usize));
                    let mut first_radio: Option<gtk4::CheckButton> = None;

                    for (idx, (title, umu_id, _, icon_opt)) in matches.iter().enumerate() {
                        let radio = gtk4::CheckButton::new();
                        radio.set_valign(gtk4::Align::Center);
                        if let Some(ref leader) = first_radio {
                            radio.set_group(Some(leader));
                        } else {
                            radio.set_active(true);
                            first_radio = Some(radio.clone());
                        }

                        let sel_ref = selected_idx.clone();
                        radio.connect_toggled(move |rb| {
                            if rb.is_active() {
                                sel_ref.set(idx);
                            }
                        });

                        let row = adw::ActionRow::builder()
                            .title(title)
                            .subtitle(umu_id)
                            .activatable_widget(&radio)
                            .build();
                        let ic = build_umu_item_icon(icon_opt.as_deref());
                        row.add_prefix(&ic);
                        row.add_suffix(&radio);
                        group.add(&row);
                    }

                    content.append(&group);
                    toolbar.set_content(Some(&content));
                    dialog.set_child(Some(&toolbar));

                    {
                        let dlg_weak = dialog.downgrade();
                        cancel_btn.connect_clicked(move |_| {
                            if let Some(d) = dlg_weak.upgrade() {
                                d.close();
                            }
                        });
                    }

                    {
                        let dlg_weak = dialog.downgrade();
                        let matches = Rc::new(matches);
                        enable_btn.connect_clicked(move |_| {
                            if let Some((_, umu_id, umu_store, _)) =
                                matches.get(selected_idx.get())
                            {
                                apply_umu(umu_id.clone(), umu_store.clone());
                            }
                            if let Some(d) = dlg_weak.upgrade() {
                                d.close();
                            }
                        });
                    }

                    dialog.present(Some(&win_curr));
                } else {
                    let dialog = adw::AlertDialog::builder()
                        .heading(&tr("No Game Fixes Found"))
                        .body(&tr("No UMU game fixes were found for this game."))
                        .build();
                    dialog.add_response("ok", &tr("OK"));
                    dialog.set_default_response(Some("ok"));
                    dialog.set_close_response("ok");
                    dialog.choose(&win_curr, gio::Cancellable::NONE, |_| {});
                }

                glib::ControlFlow::Break
            });
        });
    }

    // Change Game Icon handler
    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        let win_weak = win.downgrade();
        let preview_weak = icon_preview.downgrade();
        change_icon_btn.connect_clicked(move |_| {
            let Some(win_curr) = win_weak.upgrade() else {
                return;
            };
            let dialog = gtk4::FileDialog::builder()
                .title(tr("Select Game Icon"))
                .modal(true)
                .build();

            let all_filter = gtk4::FileFilter::new();
            all_filter.set_name(Some(&tr("Images & Executables")));
            for pat in [
                "*.png", "*.PNG", "*.jpg", "*.JPG", "*.jpeg", "*.JPEG", "*.webp", "*.WEBP",
                "*.svg", "*.SVG", "*.ico", "*.ICO", "*.bmp", "*.BMP", "*.exe", "*.EXE",
                "*.dll", "*.DLL",
            ] {
                all_filter.add_pattern(pat);
            }

            let img_filter = gtk4::FileFilter::new();
            img_filter.set_name(Some(&tr("Images")));
            for pat in [
                "*.png", "*.PNG", "*.jpg", "*.JPG", "*.jpeg", "*.JPEG", "*.webp", "*.WEBP",
                "*.svg", "*.SVG", "*.ico", "*.ICO", "*.bmp", "*.BMP",
            ] {
                img_filter.add_pattern(pat);
            }

            let exe_filter = gtk4::FileFilter::new();
            exe_filter.set_name(Some(&tr("Windows Executable (*.exe)")));
            for pat in ["*.exe", "*.EXE", "*.dll", "*.DLL"] {
                exe_filter.add_pattern(pat);
            }

            let filters = gio::ListStore::new::<gtk4::FileFilter>();
            filters.append(&all_filter);
            filters.append(&img_filter);
            filters.append(&exe_filter);
            dialog.set_filters(Some(&filters));
            dialog.set_default_filter(Some(&all_filter));

            let initial_dir = cfg_state.borrow().container_dir.clone();
            if initial_dir.is_dir() {
                dialog.set_initial_folder(Some(&gio::File::for_path(&initial_dir)));
            }

            let cfg_state = cfg_state.clone();
            let save_now = save_now.clone();
            let win_weak = win_weak.clone();
            let preview_weak = preview_weak.clone();
            dialog.open(Some(&win_curr), gio::Cancellable::NONE, move |res| {
                let Ok(file) = res else {
                    return;
                };
                let Some(src_path) = file.path() else {
                    return;
                };
                let out_png = cfg_state.borrow().container_dir.join("icon.png");
                match import_custom_icon_to_png(&src_path, &out_png) {
                    Ok(()) => {
                        cfg_state.borrow_mut().icon_png = Some(out_png.clone());
                        save_now();
                        if let Some(preview) = preview_weak.upgrade() {
                            if let Ok(tex) = gdk4::Texture::from_filename(&out_png) {
                                preview.set_paintable(Some(&tex));
                            }
                        }
                    }
                    Err(err) => {
                        if let Some(w) = win_weak.upgrade() {
                            let alert = adw::AlertDialog::builder()
                                .heading(&tr("Could Not Change Icon"))
                                .body(&err.to_string())
                                .build();
                            alert.add_response("ok", &tr("OK"));
                            alert.set_default_response(Some("ok"));
                            alert.set_close_response("ok");
                            alert.choose(&w, gio::Cancellable::NONE, |_| {});
                        }
                    }
                }
            });
        });
    }

    // Shader Cache & Launch Logs refresh helpers
    let refresh_shader_cache: Rc<dyn Fn()> = {
        let cfg_state = cfg_state.clone();
        let row_weak = shader_cache_row.downgrade();
        let btn_weak = clear_cache_btn.downgrade();
        Rc::new(move || {
            let cache_dir = cfg_state.borrow().container_dir.join("shadercache");
            let (tx, rx) = mpsc::channel::<u64>();
            std::thread::spawn(move || {
                let bytes = if cache_dir.is_dir() {
                    calculate_dir_size_and_count(&cache_dir).0
                } else {
                    0
                };
                let _ = tx.send(bytes);
            });
            let row_w = row_weak.clone();
            let btn_w = btn_weak.clone();
            glib::timeout_add_local(Duration::from_millis(50), move || {
                let Ok(bytes) = rx.try_recv() else {
                    if row_w.upgrade().is_none() {
                        return glib::ControlFlow::Break;
                    }
                    return glib::ControlFlow::Continue;
                };
                if let Some(r) = row_w.upgrade() {
                    r.set_subtitle(&format_size_si(bytes));
                }
                if let Some(b) = btn_w.upgrade() {
                    b.set_sensitive(bytes > 0);
                }
                glib::ControlFlow::Break
            });
        })
    };
    refresh_shader_cache();

    let refresh_logs_buttons: Rc<dyn Fn()> = {
        let cfg_state = cfg_state.clone();
        let last_w = last_log_btn.downgrade();
        let old_w = old_log_btn.downgrade();
        Rc::new(move || {
            let cdir = cfg_state.borrow().container_dir.clone();
            if let Some(b) = last_w.upgrade() {
                b.set_sensitive(cdir.join("last-run.log").is_file());
            }
            if let Some(b) = old_w.upgrade() {
                b.set_sensitive(cdir.join("last-run-old.log").is_file());
            }
        })
    };

    // Clear Shader Cache handler
    {
        let cfg_state = cfg_state.clone();
        let win_weak = win.downgrade();
        let row_weak = shader_cache_row.downgrade();
        let btn_weak = clear_cache_btn.downgrade();
        clear_cache_btn.connect_clicked(move |btn| {
            let Some(win_curr) = win_weak.upgrade() else {
                return;
            };
            let container_dir = cfg_state.borrow().container_dir.clone();
            if running_game_state(&container_dir).is_some() {
                let alert = adw::AlertDialog::builder()
                    .heading(&tr("Game is Running"))
                    .body(&tr("Please stop the game before clearing its shader cache."))
                    .build();
                alert.add_response("ok", &tr("OK"));
                alert.set_default_response(Some("ok"));
                alert.set_close_response("ok");
                alert.choose(&win_curr, gio::Cancellable::NONE, |_| {});
                return;
            }

            btn.set_sensitive(false);
            if let Some(r) = row_weak.upgrade() {
                r.set_subtitle(&tr("Clearing..."));
            }

            let cache_dir = container_dir.join("shadercache");
            let (tx, rx) = mpsc::channel::<()>();
            std::thread::spawn(move || {
                let _ = delete_dir_with_progress(&cache_dir, |_, _, _| {});
                let _ = tx.send(());
            });

            let row_w = row_weak.clone();
            let btn_w = btn_weak.clone();
            glib::timeout_add_local(Duration::from_millis(50), move || {
                if rx.try_recv().is_ok() {
                    if let Some(r) = row_w.upgrade() {
                        r.set_subtitle(&format_size_si(0));
                    }
                    if let Some(b) = btn_w.upgrade() {
                        b.set_sensitive(false);
                    }
                    return glib::ControlFlow::Break;
                }
                if row_w.upgrade().is_none() {
                    return glib::ControlFlow::Break;
                }
                glib::ControlFlow::Continue
            });
        });
    }

    // Launch Logs button handlers
    {
        let cfg_state = cfg_state.clone();
        let win_weak = win.downgrade();
        last_log_btn.connect_clicked(move |_| {
            let Some(win_curr) = win_weak.upgrade() else {
                return;
            };
            let snap = cfg_state.borrow().clone();
            let log_path = snap.container_dir.join("last-run.log");
            let title = format!("{} — {}", snap.name, tr("Last Log"));
            present_log_viewer_dialog(&win_curr, &title, log_path);
        });
    }
    {
        let cfg_state = cfg_state.clone();
        let win_weak = win.downgrade();
        old_log_btn.connect_clicked(move |_| {
            let Some(win_curr) = win_weak.upgrade() else {
                return;
            };
            let snap = cfg_state.borrow().clone();
            let log_path = snap.container_dir.join("last-run-old.log");
            let title = format!("{} — {}", snap.name, tr("Previous"));
            present_log_viewer_dialog(&win_curr, &title, log_path);
        });
    }

    // Move to Another Disk handler
    {
        let cfg_state = cfg_state.clone();
        let on_saved = on_saved.clone();
        let win_weak = win.downgrade();
        let refresh_sc = refresh_shader_cache.clone();
        let refresh_lg = refresh_logs_buttons.clone();
        move_disk_btn.connect_clicked(move |_| {
            let Some(win_curr) = win_weak.upgrade() else {
                return;
            };
            let cfg_snap = cfg_state.borrow().clone();

            if running_game_state(&cfg_snap.container_dir).is_some() {
                let alert = adw::AlertDialog::builder()
                    .heading(&tr("Game is Running"))
                    .body(&tr("Please stop the game before moving it to another disk."))
                    .build();
                alert.add_response("ok", &tr("OK"));
                alert.set_default_response(Some("ok"));
                alert.set_close_response("ok");
                alert.choose(&win_curr, gio::Cancellable::NONE, |_| {});
                return;
            }

            let cfg_state_done = cfg_state.clone();
            let on_saved_done = on_saved.clone();
            let refresh_sc_done = refresh_sc.clone();
            let refresh_lg_done = refresh_lg.clone();
            present_move_disk_dialog(
                &win_curr,
                cfg_snap,
                Rc::new(move |new_cfg| {
                    *cfg_state_done.borrow_mut() = new_cfg;
                    refresh_sc_done();
                    refresh_lg_done();
                    on_saved_done();
                }),
            );
        });
    }

    // Run .exe in Prefix handler
    {
        let cfg_state = cfg_state.clone();
        let protons_clone = protons.clone();
        let win_weak = win.downgrade();
        run_in_pfx_btn.connect_clicked(move |_| {
            let Some(win_curr) = win_weak.upgrade() else {
                return;
            };
            let dialog = gtk4::FileDialog::builder()
                .title(tr("Select Executable (.exe)"))
                .modal(true)
                .build();

            let filter = gtk4::FileFilter::new();
            filter.set_name(Some(&tr("Windows Executable (*.exe)")));
            filter.add_pattern("*.exe");
            filter.add_pattern("*.EXE");
            filter.add_pattern("*.msi");
            filter.add_pattern("*.MSI");
            let filters = gio::ListStore::new::<gtk4::FileFilter>();
            filters.append(&filter);
            dialog.set_filters(Some(&filters));

            let cfg_inner = cfg_state.clone();
            let protons_inner = protons_clone.clone();
            dialog.open(Some(&win_curr), gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res {
                    if let Some(chosen_exe) = file.path() {
                        let cfg = cfg_inner.borrow().clone();
                        let tool = protons_inner
                            .iter()
                            .find(|t| {
                                t.name == cfg.proton_name
                                    || t.dir_path == cfg.proton_dir
                                    || t.name.trim_end_matches(" (Steam)") == cfg.proton_name.trim_end_matches(" (Steam)")
                            })
                            .cloned()
                            .or_else(|| protons_inner.first().cloned());
                        if let Some(t) = tool {
                            let _ = spawn_with_proton_config(&t, &cfg, Some(&chosen_exe));
                        }
                    }
                }
            });
        });
    }

    // winecfg button handler
    {
        let cfg_state = cfg_state.clone();
        let protons_clone = protons.clone();
        winecfg_btn.connect_clicked(move |_| {
            let cfg = cfg_state.borrow().clone();
            let tool = protons_clone
                .iter()
                .find(|t| {
                    t.name == cfg.proton_name
                        || t.dir_path == cfg.proton_dir
                        || t.name.trim_end_matches(" (Steam)") == cfg.proton_name.trim_end_matches(" (Steam)")
                })
                .cloned()
                .or_else(|| protons_clone.first().cloned());
            if let Some(t) = tool {
                let _ = spawn_winecfg(&t, &cfg);
            }
        });
    }

    // Winetricks button handler
    {
        let cfg_state = cfg_state.clone();
        let protons_clone = protons.clone();
        winetricks_btn.connect_clicked(move |_| {
            let cfg = cfg_state.borrow().clone();
            let tool = protons_clone
                .iter()
                .find(|t| {
                    t.name == cfg.proton_name
                        || t.dir_path == cfg.proton_dir
                        || t.name.trim_end_matches(" (Steam)") == cfg.proton_name.trim_end_matches(" (Steam)")
                })
                .cloned()
                .or_else(|| protons_clone.first().cloned());
            if let Some(t) = tool {
                let _ = spawn_winetricks(&t, &cfg);
            }
        });
    }

    // Dependencies subpage handler (pushes onto NavigationView)
    {
        let nav_view_weak = nav_view.downgrade();
        let cfg_state = cfg_state.clone();
        let protons_clone = protons.clone();
        let save_now = save_now.clone();
        deps_row.connect_activated(move |_| {
            if let Some(nv) = nav_view_weak.upgrade() {
                let page = build_dependencies_page(
                    cfg_state.clone(),
                    protons_clone.clone(),
                    save_now.clone(),
                );
                nv.push(&page);
            }
        });
    }

    // Reset Prefix button handler
    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        reset_pfx_btn.connect_clicked(move |btn| {
            let container_dir = cfg_state.borrow().container_dir.clone();
            let pfx_dir = container_dir.join("pfx");
            let _ = fs::remove_dir_all(&pfx_dir);
            let _ = fs::create_dir_all(&pfx_dir);
            for meta_file in ["version", "tracked_files", "config_info", "pfx.lock"] {
                let _ = fs::remove_file(container_dir.join(meta_file));
            }
            cfg_state.borrow_mut().installed_runtimes.clear();
            save_now();
            btn.set_label(&tr("Prefix Reset!"));
            btn.set_sensitive(false);
        });
    }

    // Live saving handlers for all switches/combos
    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        desktop_shortcut_row.connect_active_notify(move |row| {
            let active = row.is_active();
            cfg_state.borrow_mut().desktop_shortcut = active;
            save_now();
        });
    }

    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        hide_game_row.connect_active_notify(move |row| {
            let active = row.is_active();
            cfg_state.borrow_mut().hidden = active;
            save_now();
        });
    }

    {
        let cfg_state = cfg_state.clone();
        let protons_clone = protons.clone();
        let save_now = save_now.clone();
        proton_row.connect_selected_notify(move |row| {
            let idx = row.selected() as usize;
            if let Some(tool) = protons_clone.get(idx) {
                let mut cfg = cfg_state.borrow_mut();
                cfg.proton_name = tool.name.clone();
                cfg.proton_dir = tool.dir_path.clone();
                drop(cfg);
                save_now();
            }
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        slr_switch.connect_state_set(move |_, state| {
            if resetting.get() {
                return glib::Propagation::Proceed;
            }
            cfg_state.borrow_mut().steam_runtime = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        args_row.connect_changed(move |entry| {
            if resetting.get() {
                return;
            }
            cfg_state.borrow_mut().launch_args = entry.text().to_string();
            save_now();
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        sync_row.connect_selected_notify(move |row| {
            if resetting.get() {
                return;
            }
            let mode = match row.selected() {
                0 => SyncMode::Fsync,
                1 => SyncMode::Ntsync,
                2 => SyncMode::Esync,
                _ => SyncMode::None,
            };
            cfg_state.borrow_mut().sync_mode = mode;
            save_now();
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        wayland_switch.connect_state_set(move |_, state| {
            if resetting.get() {
                return glib::Propagation::Proceed;
            }
            cfg_state.borrow_mut().wayland = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        hdr_switch.connect_state_set(move |_, state| {
            if resetting.get() {
                return glib::Propagation::Proceed;
            }
            cfg_state.borrow_mut().hdr = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        dgpu_switch.connect_state_set(move |_, state| {
            if resetting.get() {
                return glib::Propagation::Proceed;
            }
            cfg_state.borrow_mut().discrete_gpu = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        nvapi_switch.connect_state_set(move |_, state| {
            if resetting.get() {
                return glib::Propagation::Proceed;
            }
            cfg_state.borrow_mut().nvapi = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        fsr_switch.connect_state_set(move |_, state| {
            if resetting.get() {
                return glib::Propagation::Proceed;
            }
            cfg_state.borrow_mut().fsr = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        let fsr4_warn_weak = fsr4_warn_icon.downgrade();
        fsr4_switch.connect_state_set(move |_, state| {
            if resetting.get() {
                return glib::Propagation::Proceed;
            }
            cfg_state.borrow_mut().fsr4 = state;
            if let Some(w) = fsr4_warn_weak.upgrade() {
                w.set_visible(!has_fsr4_supported_gpu() && state);
            }
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        xess_switch.connect_state_set(move |_, state| {
            if resetting.get() {
                return glib::Propagation::Proceed;
            }
            cfg_state.borrow_mut().xess_upgrade = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        rt_switch.connect_state_set(move |_, state| {
            if resetting.get() {
                return glib::Propagation::Proceed;
            }
            cfg_state.borrow_mut().ray_tracing = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        async_switch.connect_state_set(move |_, state| {
            if resetting.get() {
                return glib::Propagation::Proceed;
            }
            cfg_state.borrow_mut().dxvk_async = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        vkbasalt_switch.connect_state_set(move |_, state| {
            if resetting.get() {
                return glib::Propagation::Proceed;
            }
            cfg_state.borrow_mut().vkbasalt = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        gamemode_switch.connect_state_set(move |_, state| {
            if resetting.get() {
                return glib::Propagation::Proceed;
            }
            cfg_state.borrow_mut().gamemode = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        mangohud_switch.connect_state_set(move |_, state| {
            if resetting.get() {
                return glib::Propagation::Proceed;
            }
            cfg_state.borrow_mut().mangohud = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        dxvk_hud_switch.connect_state_set(move |_, state| {
            if resetting.get() {
                return glib::Propagation::Proceed;
            }
            cfg_state.borrow_mut().dxvk_hud = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let resetting = resetting.clone();
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        gamescope_switch.connect_state_set(move |_, state| {
            if resetting.get() {
                return glib::Propagation::Proceed;
            }
            cfg_state.borrow_mut().gamescope = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    // Program Name update handler (updates doors.json + .desktop shortcut + window/library title)
    let apply_name_change: Rc<dyn Fn(&str)> = {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        let win_weak = win.downgrade();
        let page_weak = main_page.downgrade();
        let wt_weak = window_title.downgrade();
        Rc::new(move |raw_text: &str| {
            let trimmed = raw_text.trim();
            if trimmed.is_empty() {
                return;
            }
            let mut cfg = cfg_state.borrow_mut();
            if cfg.name != trimmed {
                remove_desktop_shortcut(&cfg);
                cfg.name = trimmed.to_string();
                cfg.slug = crate::detector::slugify(trimmed);
                let new_title = format!("{} — {}", cfg.name, tr("Settings"));
                if let Some(w) = win_weak.upgrade() {
                    w.set_title(Some(&new_title));
                }
                if let Some(p) = page_weak.upgrade() {
                    p.set_title(&new_title);
                }
                if let Some(wt) = wt_weak.upgrade() {
                    wt.set_title(&new_title);
                }
                drop(cfg);
                save_now();
            }
        })
    };

    {
        let apply_name = apply_name_change.clone();
        name_row.connect_apply(move |entry| {
            apply_name(&entry.text());
        });
    }

    // Folder Name update handler (renames folder on disk, updates all json paths, rewrites .desktop)
    let apply_folder_change: Rc<dyn Fn(&str)> = {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        let folder_row_weak = folder_row.downgrade();
        Rc::new(move |raw_text: &str| {
            let mut cfg = cfg_state.borrow_mut();
            match cfg.rename_container(raw_text) {
                Ok(()) => {
                    let actual = cfg
                        .container_dir
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();
                    if let Some(row) = folder_row_weak.upgrade() {
                        if row.text().as_str() != actual {
                            row.set_text(&actual);
                        }
                    }
                    drop(cfg);
                    save_now();
                }
                Err(e) => {
                    eprintln!("Doors rename_container error: {e}");
                    let current = cfg
                        .container_dir
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();
                    if let Some(row) = folder_row_weak.upgrade() {
                        row.set_text(&current);
                    }
                }
            }
        })
    };

    {
        let apply_folder = apply_folder_change.clone();
        folder_row.connect_apply(move |entry| {
            apply_folder(&entry.text());
        });
    }

    {
        let apply_name = apply_name_change.clone();
        let apply_folder = apply_folder_change.clone();
        let name_row_close = name_row.downgrade();
        let folder_row_close = folder_row.downgrade();
        win.connect_close_request(move |_| {
            if let Some(r) = name_row_close.upgrade() {
                apply_name(&r.text());
            }
            if let Some(r) = folder_row_close.upgrade() {
                apply_folder(&r.text());
            }
            glib::Propagation::Proceed
        });
    }

    {
        let key_ctrl = gtk4::EventControllerKey::new();
        let win_weak = win.downgrade();
        let nav_weak = nav_view.downgrade();
        key_ctrl.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gtk4::gdk::Key::Escape {
                if let Some(nv) = nav_weak.upgrade() {
                    if nv
                        .visible_page()
                        .and_then(|p| p.tag())
                        .as_deref()
                        == Some("dependencies")
                    {
                        nv.pop();
                        return glib::Propagation::Stop;
                    }
                }
                if let Some(w) = win_weak.upgrade() {
                    w.close();
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        win.add_controller(key_ctrl);
    }

    win.present();
}

enum RuntimeInstallMessage {
    Status(String),
    Finished(Result<(), String>),
}

/// Sliding subpage inside Settings allowing one-click installation of official vendor runtimes.
fn build_dependencies_page(
    cfg_state: Rc<RefCell<DoorsGameConfig>>,
    protons: Vec<ProtonTool>,
    save_now: Rc<dyn Fn()>,
) -> adw::NavigationPage {
    let toolbar_view = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    toolbar_view.add_top_bar(&header);

    let root_box = gtk4::Box::new(gtk4::Orientation::Vertical, 0);

    let search_entry = gtk4::SearchEntry::builder()
        .placeholder_text(tr("Search dependencies..."))
        .hexpand(true)
        .build();
    let search_clamp = adw::Clamp::builder()
        .maximum_size(520)
        .margin_top(12)
        .margin_bottom(8)
        .margin_start(16)
        .margin_end(16)
        .child(&search_entry)
        .build();
    root_box.append(&search_clamp);

    let scrolled = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vexpand(true)
        .build();

    let clamp = adw::Clamp::builder()
        .maximum_size(520)
        .margin_top(8)
        .margin_bottom(24)
        .margin_start(16)
        .margin_end(16)
        .build();

    let groups_box = gtk4::Box::new(gtk4::Orientation::Vertical, 20);

    let popular_group = adw::PreferencesGroup::builder()
        .title(tr("Popular"))
        .build();
    let more_group = adw::PreferencesGroup::builder()
        .title(tr("More Runtimes"))
        .build();
    let empty_status = adw::StatusPage::builder()
        .icon_name("system-search-symbolic")
        .title(tr("No Dependencies Found"))
        .vexpand(true)
        .visible(false)
        .build();

    let mut filterable_rows: Vec<(bool, String, glib::WeakRef<adw::ActionRow>)> = Vec::new();

    for &pkg in crate::runtimes::OFFICIAL_RUNTIMES {
        let subtitle = tr(pkg.description_key);
        let row = adw::ActionRow::builder()
            .title(pkg.name)
            .subtitle(&subtitle)
            .use_markup(false)
            .build();

        let suffix_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        suffix_box.set_valign(gtk4::Align::Center);

        let status_label = gtk4::Label::builder()
            .visible(false)
            .css_classes(["dim-label", "caption"])
            .build();

        let spinner = gtk4::Spinner::builder().visible(false).build();

        let is_installed = cfg_state
            .borrow()
            .installed_runtimes
            .iter()
            .any(|id| id == pkg.id);

        let installed_icon = gtk4::Image::from_icon_name("emblem-ok-symbolic");
        installed_icon.add_css_class("success");
        installed_icon.set_tooltip_text(Some(&tr("Installed")));
        installed_icon.set_visible(is_installed);

        let action_btn = gtk4::Button::builder()
            .valign(gtk4::Align::Center)
            .width_request(92)
            .build();
        if is_installed {
            action_btn.set_label(&tr("Reinstall"));
        } else {
            action_btn.set_label(&tr("Install"));
            action_btn.add_css_class("suggested-action");
        }

        suffix_box.append(&status_label);
        suffix_box.append(&spinner);
        suffix_box.append(&installed_icon);
        suffix_box.append(&action_btn);
        row.add_suffix(&suffix_box);

        {
            let cfg_state = cfg_state.clone();
            let protons_clone = protons.clone();
            let save_now = save_now.clone();
            let btn_weak = action_btn.downgrade();
            let spin_weak = spinner.downgrade();
            let label_weak = status_label.downgrade();
            let icon_weak = installed_icon.downgrade();

            action_btn.connect_clicked(move |btn| {
                let cfg_snap = cfg_state.borrow().clone();
                let tool = protons_clone
                    .iter()
                    .find(|t| {
                        t.name == cfg_snap.proton_name
                            || t.dir_path == cfg_snap.proton_dir
                            || t.name.trim_end_matches(" (Steam)")
                                == cfg_snap.proton_name.trim_end_matches(" (Steam)")
                    })
                    .cloned()
                    .or_else(|| protons_clone.first().cloned());

                let Some(tool) = tool else {
                    if let Some(lbl) = label_weak.upgrade() {
                        lbl.set_text(&format!("{} Proton not found", tr("Error:")));
                        lbl.set_visible(true);
                    }
                    return;
                };

                btn.set_sensitive(false);
                if let Some(spin) = spin_weak.upgrade() {
                    spin.set_visible(true);
                    spin.start();
                }
                if let Some(lbl) = label_weak.upgrade() {
                    lbl.set_text(&tr("Downloading..."));
                    lbl.set_visible(true);
                }

                let (tx, rx) = mpsc::channel::<RuntimeInstallMessage>();
                std::thread::spawn(move || {
                    let tx_status = tx.clone();
                    let res = crate::runtimes::install_runtime_in_prefix(
                        &pkg,
                        &tool,
                        &cfg_snap,
                        move |text| {
                            let _ = tx_status.send(RuntimeInstallMessage::Status(text.to_string()));
                        },
                    );
                    let _ = tx.send(RuntimeInstallMessage::Finished(
                        res.map_err(|e| e.to_string()),
                    ));
                });

                let cfg_done = cfg_state.clone();
                let save_done = save_now.clone();
                let btn_ui = btn_weak.clone();
                let spin_ui = spin_weak.clone();
                let label_ui = label_weak.clone();
                let icon_ui = icon_weak.clone();
                glib::timeout_add_local(Duration::from_millis(100), move || {
                    while let Ok(msg) = rx.try_recv() {
                        match msg {
                            RuntimeInstallMessage::Status(text) => {
                                if let Some(lbl) = label_ui.upgrade() {
                                    lbl.set_text(&text);
                                    lbl.set_visible(true);
                                }
                            }
                            RuntimeInstallMessage::Finished(Ok(())) => {
                                {
                                    let mut cfg = cfg_done.borrow_mut();
                                    if !cfg.installed_runtimes.iter().any(|id| id == pkg.id) {
                                        cfg.installed_runtimes.push(pkg.id.to_string());
                                    }
                                }
                                save_done();
                                if let Some(spin) = spin_ui.upgrade() {
                                    spin.stop();
                                    spin.set_visible(false);
                                }
                                if let Some(lbl) = label_ui.upgrade() {
                                    lbl.set_visible(false);
                                }
                                if let Some(ic) = icon_ui.upgrade() {
                                    ic.set_visible(true);
                                }
                                if let Some(b) = btn_ui.upgrade() {
                                    b.set_label(&tr("Reinstall"));
                                    b.remove_css_class("suggested-action");
                                    b.set_sensitive(true);
                                }
                                return glib::ControlFlow::Break;
                            }
                            RuntimeInstallMessage::Finished(Err(err)) => {
                                if let Some(spin) = spin_ui.upgrade() {
                                    spin.stop();
                                    spin.set_visible(false);
                                }
                                if let Some(lbl) = label_ui.upgrade() {
                                    lbl.set_text(&format!("{} {}", tr("Error:"), err));
                                    lbl.set_visible(true);
                                }
                                if let Some(b) = btn_ui.upgrade() {
                                    b.set_sensitive(true);
                                }
                                return glib::ControlFlow::Break;
                            }
                        }
                    }
                    glib::ControlFlow::Continue
                });
            });
        }

        if pkg.popular {
            popular_group.add(&row);
        } else {
            more_group.add(&row);
        }

        let search_haystack = format!(
            "{} {} {} {}",
            pkg.name, subtitle, pkg.keywords, pkg.id
        )
        .to_lowercase();
        filterable_rows.push((pkg.popular, search_haystack, row.downgrade()));
    }

    groups_box.append(&popular_group);
    groups_box.append(&more_group);
    groups_box.append(&empty_status);

    {
        let pop_weak = popular_group.downgrade();
        let more_weak = more_group.downgrade();
        let empty_weak = empty_status.downgrade();
        search_entry.connect_search_changed(move |entry| {
            let query = entry.text().trim().to_lowercase();
            let mut pop_visible = 0usize;
            let mut more_visible = 0usize;

            for (is_pop, haystack, row_weak) in &filterable_rows {
                let matched = query.is_empty() || haystack.contains(&query);
                if let Some(row) = row_weak.upgrade() {
                    row.set_visible(matched);
                }
                if matched {
                    if *is_pop {
                        pop_visible += 1;
                    } else {
                        more_visible += 1;
                    }
                }
            }

            if let Some(pop) = pop_weak.upgrade() {
                pop.set_visible(pop_visible > 0);
            }
            if let Some(more) = more_weak.upgrade() {
                more.set_visible(more_visible > 0);
            }
            if let Some(empty) = empty_weak.upgrade() {
                empty.set_visible(pop_visible == 0 && more_visible == 0);
            }
        });
    }

    clamp.set_child(Some(&groups_box));
    scrolled.set_child(Some(&clamp));
    root_box.append(&scrolled);
    toolbar_view.set_content(Some(&root_box));

    adw::NavigationPage::builder()
        .title(tr("Dependencies"))
        .tag("dependencies")
        .child(&toolbar_view)
        .build()
}

/// Popover attached to the NVIDIA DLSS / NVAPI gear icon (`⚙`) for DLSS preset selection,
/// forced DLAA, and the on-screen DLSS debug indicator.
fn build_dlss_popover(
    cfg_state: Rc<RefCell<DoorsGameConfig>>,
    on_saved: Rc<dyn Fn()>,
) -> gtk4::Popover {
    let popover = gtk4::Popover::new();
    popover.set_autohide(true);

    let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    vbox.set_margin_top(14);
    vbox.set_margin_bottom(14);
    vbox.set_margin_start(14);
    vbox.set_margin_end(14);
    vbox.set_width_request(280);

    let cfg_init = cfg_state.borrow().clone();

    let preset_options: [(&str, String); 12] = [
        ("", tr("Default")),
        ("latest", tr("Latest")),
        ("m", "Preset M (Transformer)".to_string()),
        ("l", "Preset L (Transformer)".to_string()),
        ("k", "Preset K (Transformer)".to_string()),
        ("j", "Preset J (Transformer)".to_string()),
        ("f", "Preset F (CNN)".to_string()),
        ("e", "Preset E (CNN)".to_string()),
        ("d", "Preset D (CNN)".to_string()),
        ("c", "Preset C (CNN)".to_string()),
        ("b", "Preset B (CNN)".to_string()),
        ("a", "Preset A (CNN)".to_string()),
    ];

    let preset_labels: Vec<&str> = preset_options.iter().map(|(_, lbl)| lbl.as_str()).collect();
    let preset_model = gtk4::StringList::new(&preset_labels);

    let preset_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let preset_lbl = gtk4::Label::new(Some(&tr("DLSS Preset")));
    preset_lbl.set_hexpand(true);
    preset_lbl.set_xalign(0.0);
    let preset_dropdown = gtk4::DropDown::new(Some(preset_model), gtk4::Expression::NONE);

    let normalized_cur = cfg_init.dlss_preset.trim().to_ascii_lowercase();
    let cur_key = normalized_cur
        .strip_prefix("render_preset_")
        .unwrap_or(&normalized_cur);
    let init_idx = preset_options
        .iter()
        .position(|(val, _)| *val == cur_key)
        .unwrap_or(0) as u32;
    preset_dropdown.set_selected(init_idx);

    preset_box.append(&preset_lbl);
    preset_box.append(&preset_dropdown);

    let dlaa_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let dlaa_lbl = gtk4::Label::new(Some(&tr("Force DLAA")));
    dlaa_lbl.set_hexpand(true);
    dlaa_lbl.set_xalign(0.0);
    let dlaa_switch = gtk4::Switch::builder()
        .active(cfg_init.dlss_dlaa)
        .valign(gtk4::Align::Center)
        .build();
    dlaa_box.append(&dlaa_lbl);
    dlaa_box.append(&dlaa_switch);

    let indicator_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let indicator_lbl = gtk4::Label::new(Some(&tr("DLSS Indicator")));
    indicator_lbl.set_hexpand(true);
    indicator_lbl.set_xalign(0.0);
    let indicator_switch = gtk4::Switch::builder()
        .active(cfg_init.dlss_indicator)
        .valign(gtk4::Align::Center)
        .build();
    indicator_box.append(&indicator_lbl);
    indicator_box.append(&indicator_switch);

    let sep = gtk4::Separator::new(gtk4::Orientation::Horizontal);
    sep.set_margin_top(4);

    let done_btn = gtk4::Button::builder()
        .label(&tr("Done"))
        .valign(gtk4::Align::Center)
        .halign(gtk4::Align::End)
        .width_request(80)
        .build();
    done_btn.add_css_class("suggested-action");

    let pop_weak = popover.downgrade();
    done_btn.connect_clicked(move |_| {
        if let Some(p) = pop_weak.upgrade() {
            p.popdown();
        }
    });

    let btn_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    btn_box.set_halign(gtk4::Align::End);
    btn_box.append(&done_btn);

    vbox.append(&preset_box);
    vbox.append(&dlaa_box);
    vbox.append(&indicator_box);
    vbox.append(&sep);
    vbox.append(&btn_box);
    popover.set_child(Some(&vbox));

    let preset_values: Vec<&'static str> = preset_options.iter().map(|(val, _)| *val).collect();
    let save_dlss = {
        let cfg_state = cfg_state.clone();
        let on_saved = on_saved.clone();
        let dd_weak = preset_dropdown.downgrade();
        let dlaa_weak = dlaa_switch.downgrade();
        let ind_weak = indicator_switch.downgrade();
        Rc::new(move || {
            let mut cfg = cfg_state.borrow_mut();
            if let Some(dd) = dd_weak.upgrade() {
                if let Some(&val) = preset_values.get(dd.selected() as usize) {
                    cfg.dlss_preset = val.to_string();
                }
            }
            if let Some(sw) = dlaa_weak.upgrade() {
                cfg.dlss_dlaa = sw.is_active();
            }
            if let Some(sw) = ind_weak.upgrade() {
                cfg.dlss_indicator = sw.is_active();
            }
            let cloned = cfg.clone();
            drop(cfg);
            let _ = save_config_and_create_desktop_entry(&cloned);
            on_saved();
        })
    };

    {
        let s = save_dlss.clone();
        preset_dropdown.connect_selected_notify(move |_| s());
    }
    {
        let s = save_dlss.clone();
        dlaa_switch.connect_active_notify(move |_| s());
    }
    {
        let s = save_dlss.clone();
        indicator_switch.connect_active_notify(move |_| s());
    }

    let key_ctrl = gtk4::EventControllerKey::new();
    let pop_weak2 = popover.downgrade();
    key_ctrl.connect_key_pressed(move |_, keyval, _, _| {
        if keyval == gtk4::gdk::Key::Escape {
            if let Some(p) = pop_weak2.upgrade() {
                p.popdown();
                return glib::Propagation::Stop;
            }
        }
        glib::Propagation::Proceed
    });
    popover.add_controller(key_ctrl);

    popover
}




/// Popover attached to the FSR 4 gear icon (`⚙`) for RDNA 3 compatibility mode and indicator overlay.
fn build_fsr4_popover(
    cfg_state: Rc<RefCell<DoorsGameConfig>>,
    on_saved: Rc<dyn Fn()>,
) -> gtk4::Popover {
    let popover = gtk4::Popover::new();
    popover.set_autohide(true);

    let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    vbox.set_margin_top(14);
    vbox.set_margin_bottom(14);
    vbox.set_margin_start(14);
    vbox.set_margin_end(14);
    vbox.set_width_request(280);

    let cfg_init = cfg_state.borrow().clone();

    let rdna3_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let rdna3_lbl = gtk4::Label::new(Some(&tr("RDNA 3 Compatibility Mode")));
    rdna3_lbl.set_hexpand(true);
    rdna3_lbl.set_xalign(0.0);
    let rdna3_switch = gtk4::Switch::builder()
        .active(cfg_init.fsr4_rdna3)
        .valign(gtk4::Align::Center)
        .build();
    rdna3_box.append(&rdna3_lbl);
    rdna3_box.append(&rdna3_switch);

    let ind_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let ind_lbl = gtk4::Label::new(Some(&tr("FSR 4 Indicator")));
    ind_lbl.set_hexpand(true);
    ind_lbl.set_xalign(0.0);
    let ind_switch = gtk4::Switch::builder()
        .active(cfg_init.fsr4_indicator)
        .valign(gtk4::Align::Center)
        .build();
    ind_box.append(&ind_lbl);
    ind_box.append(&ind_switch);

    let sep = gtk4::Separator::new(gtk4::Orientation::Horizontal);
    sep.set_margin_top(4);

    let done_btn = gtk4::Button::builder()
        .label(&tr("Done"))
        .valign(gtk4::Align::Center)
        .halign(gtk4::Align::End)
        .width_request(80)
        .build();
    done_btn.add_css_class("suggested-action");

    let pop_weak = popover.downgrade();
    done_btn.connect_clicked(move |_| {
        if let Some(p) = pop_weak.upgrade() {
            p.popdown();
        }
    });

    let btn_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    btn_box.set_halign(gtk4::Align::End);
    btn_box.append(&done_btn);

    vbox.append(&rdna3_box);
    vbox.append(&ind_box);
    vbox.append(&sep);
    vbox.append(&btn_box);
    popover.set_child(Some(&vbox));

    let save_fsr4 = {
        let cfg_state = cfg_state.clone();
        let on_saved = on_saved.clone();
        let rdna3_weak = rdna3_switch.downgrade();
        let ind_weak = ind_switch.downgrade();
        Rc::new(move || {
            let mut cfg = cfg_state.borrow_mut();
            if let Some(sw) = rdna3_weak.upgrade() {
                cfg.fsr4_rdna3 = sw.is_active();
            }
            if let Some(sw) = ind_weak.upgrade() {
                cfg.fsr4_indicator = sw.is_active();
            }
            let cloned = cfg.clone();
            drop(cfg);
            let _ = save_config_and_create_desktop_entry(&cloned);
            on_saved();
        })
    };

    {
        let s = save_fsr4.clone();
        rdna3_switch.connect_active_notify(move |_| s());
    }
    {
        let s = save_fsr4.clone();
        ind_switch.connect_active_notify(move |_| s());
    }

    let key_ctrl = gtk4::EventControllerKey::new();
    let pop_weak2 = popover.downgrade();
    key_ctrl.connect_key_pressed(move |_, keyval, _, _| {
        if keyval == gtk4::gdk::Key::Escape {
            if let Some(p) = pop_weak2.upgrade() {
                p.popdown();
                return glib::Propagation::Stop;
            }
        }
        glib::Propagation::Proceed
    });
    popover.add_controller(key_ctrl);

    popover
}




/// Popover attached to the FSR gear icon (`⚙`) for quality mode and sharpness strength.
fn build_fsr_popover(
    cfg_state: Rc<RefCell<DoorsGameConfig>>,
    on_saved: Rc<dyn Fn()>,
) -> gtk4::Popover {
    let popover = gtk4::Popover::new();
    popover.set_autohide(true);

    let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    vbox.set_margin_top(14);
    vbox.set_margin_bottom(14);
    vbox.set_margin_start(14);
    vbox.set_margin_end(14);
    vbox.set_width_request(280);

    let cfg_init = cfg_state.borrow().clone();

    // 1. Quality Mode (Radio group using CheckButtons)
    let mode_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    let mode_lbl = gtk4::Label::new(Some(&tr("Quality Mode")));
    mode_lbl.set_xalign(0.0);
    mode_lbl.add_css_class("heading");
    mode_box.append(&mode_lbl);

    let mode_options = [
        ("", tr("Default (In-game Resolution)")),
        ("ultra", tr("Ultra Quality (1.3x)")),
        ("quality", tr("Quality (1.5x)")),
        ("balanced", tr("Balanced (1.7x)")),
        ("performance", tr("Performance (2.0x)")),
    ];

    let current_mode = cfg_init.fsr_mode.to_lowercase();
    let mut first_radio: Option<gtk4::CheckButton> = None;
    let mut radios: Vec<(String, gtk4::CheckButton)> = Vec::new();

    for (mode_val, label) in mode_options {
        let radio = gtk4::CheckButton::with_label(&label);
        if let Some(ref first) = first_radio {
            radio.set_group(Some(first));
        } else {
            first_radio = Some(radio.clone());
        }

        let is_active = if mode_val.is_empty() {
            current_mode.is_empty()
                || !["ultra", "quality", "balanced", "performance"].contains(&current_mode.as_str())
        } else {
            current_mode == mode_val
        };
        radio.set_active(is_active);

        mode_box.append(&radio);
        radios.push((mode_val.to_string(), radio));
    }

    // 2. Sharpness / Strength
    let strength_box = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
    let strength_lbl = gtk4::Label::new(Some(&tr("Sharpness / Strength")));
    strength_lbl.set_xalign(0.0);
    strength_lbl.add_css_class("heading");

    let scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 0.0, 5.0, 1.0);
    scale.set_draw_value(true);
    scale.set_value_pos(gtk4::PositionType::Right);
    scale.set_round_digits(0);
    scale.add_mark(0.0, gtk4::PositionType::Bottom, Some(&tr("Max")));
    scale.add_mark(2.0, gtk4::PositionType::Bottom, Some(&tr("Balanced")));
    scale.add_mark(5.0, gtk4::PositionType::Bottom, Some(&tr("Soft")));
    scale.set_value(cfg_init.fsr_strength.min(5) as f64);

    let strength_hint = gtk4::Label::new(Some(&tr("0 = Maximum Sharpness, 5 = Soft")));
    strength_hint.set_xalign(0.0);
    strength_hint.add_css_class("dim-label");
    strength_hint.add_css_class("caption");

    strength_box.append(&strength_lbl);
    strength_box.append(&scale);
    strength_box.append(&strength_hint);

    // 3. Separator & Done Button
    let sep = gtk4::Separator::new(gtk4::Orientation::Horizontal);
    sep.set_margin_top(4);

    let done_btn = gtk4::Button::builder()
        .label(&tr("Done"))
        .valign(gtk4::Align::Center)
        .halign(gtk4::Align::End)
        .width_request(80)
        .build();
    done_btn.add_css_class("suggested-action");

    let pop_weak = popover.downgrade();
    done_btn.connect_clicked(move |_| {
        if let Some(p) = pop_weak.upgrade() {
            p.popdown();
        }
    });

    let btn_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    btn_box.set_halign(gtk4::Align::End);
    btn_box.append(&done_btn);

    vbox.append(&mode_box);
    vbox.append(&strength_box);
    vbox.append(&sep);
    vbox.append(&btn_box);
    popover.set_child(Some(&vbox));

    let save_fsr = {
        let cfg_state = cfg_state.clone();
        let on_saved = on_saved.clone();
        let radios_weak: Vec<(String, glib::WeakRef<gtk4::CheckButton>)> = radios
            .iter()
            .map(|(m, r)| (m.clone(), r.downgrade()))
            .collect();
        let scale_weak = scale.downgrade();
        Rc::new(move || {
            let mut cfg = cfg_state.borrow_mut();
            for (mode_val, r_weak) in &radios_weak {
                if let Some(r) = r_weak.upgrade() {
                    if r.is_active() {
                        cfg.fsr_mode = mode_val.clone();
                        break;
                    }
                }
            }
            if let Some(s) = scale_weak.upgrade() {
                cfg.fsr_strength = s.value().round() as u32;
            }
            let cloned = cfg.clone();
            drop(cfg);
            let _ = save_config_and_create_desktop_entry(&cloned);
            on_saved();
        })
    };

    for (_, r) in &radios {
        let s = save_fsr.clone();
        r.connect_toggled(move |btn| {
            if btn.is_active() {
                s();
            }
        });
    }

    let s_scale = save_fsr.clone();
    scale.connect_value_changed(move |_| s_scale());

    let key_ctrl = gtk4::EventControllerKey::new();
    let pop_weak2 = popover.downgrade();
    key_ctrl.connect_key_pressed(move |_, keyval, _, _| {
        if keyval == gtk4::gdk::Key::Escape {
            if let Some(p) = pop_weak2.upgrade() {
                p.popdown();
                return glib::Propagation::Stop;
            }
        }
        glib::Propagation::Proceed
    });
    popover.add_controller(key_ctrl);

    popover
}




fn detect_primary_monitor_mode() -> (u32, u32, u32) {
    if let Some(display) = gtk4::gdk::Display::default() {
        let monitors = display.monitors();
        if let Some(obj) = monitors.item(0) {
            if let Ok(mon) = obj.downcast::<gtk4::gdk::Monitor>() {
                let geom = mon.geometry();
                let scale = if mon.has_property("scale", Some(f64::static_type())) {
                    mon.property::<f64>("scale")
                } else {
                    mon.scale_factor() as f64
                }
                .max(1.0);
                let w = ((geom.width() as f64) * scale).round().max(320.0) as u32;
                let h = ((geom.height() as f64) * scale).round().max(240.0) as u32;
                let mhz = mon.refresh_rate();
                let hz = if mhz > 0 {
                    ((mhz as u32) + 500) / 1000
                } else {
                    60
                };
                return (w, h, hz);
            }
        }
    }
    (1920, 1080, 60)
}

pub(crate) fn build_same_aspect_presets(
    native_w: u32,
    native_h: u32,
    native_hz: u32,
) -> Vec<(String, u32, u32, u32)> {
    let safe_w = native_w.max(320);
    let safe_h = native_h.max(240);
    let safe_hz = native_hz.max(1);
    let native_ratio = safe_w as f64 / safe_h as f64;

    let mut presets = vec![(
        format!("{}×{} @ {} Hz ({})", safe_w, safe_h, safe_hz, tr("Native")),
        safe_w,
        safe_h,
        safe_hz,
    )];

    let standard_candidates: &[(u32, u32)] = &[
        (3840, 2160),
        (2560, 1440),
        (1920, 1080),
        (1600, 900),
        (1280, 720),
        (3840, 2400),
        (2560, 1600),
        (1920, 1200),
        (1680, 1050),
        (1440, 900),
        (1280, 800),
        (5120, 2160),
        (3840, 1600),
        (3440, 1440),
        (2560, 1080),
        (1720, 720),
        (5120, 1440),
        (3840, 1080),
        (2560, 720),
        (3000, 2000),
        (2256, 1504),
        (1920, 1280),
        (1440, 960),
        (1600, 1200),
        (1280, 960),
        (1024, 768),
        (800, 600),
    ];

    let mut downscaled_count = 0usize;
    for &(cw, ch) in standard_candidates {
        if downscaled_count >= 4 {
            break;
        }
        if cw < safe_w && ch < safe_h {
            let ratio = cw as f64 / ch as f64;
            if (ratio - native_ratio).abs() <= 0.04 {
                presets.push((
                    format!("{}×{} @ {} Hz", cw, ch, safe_hz),
                    cw,
                    ch,
                    safe_hz,
                ));
                downscaled_count += 1;
            }
        }
    }

    if downscaled_count < 2 {
        for factor in [0.75_f64, 0.50_f64] {
            let sw = (((safe_w as f64 * factor) / 8.0).round() as u32) * 8;
            let sh = (((safe_h as f64 * factor) / 8.0).round() as u32) * 8;
            if sw >= 640
                && sh >= 360
                && sw < safe_w
                && sh < safe_h
                && !presets.iter().any(|&(_, pw, ph, _)| pw == sw && ph == sh)
            {
                presets.push((
                    format!("{}×{} @ {} Hz", sw, sh, safe_hz),
                    sw,
                    sh,
                    safe_hz,
                ));
            }
        }
    }

    presets
}

/// Popover attached to the Gamescope gear icon (`⚙`) for display settings, presets, resolution, FPS limit, and fullscreen.
fn build_gamescope_popover(
    cfg_state: Rc<RefCell<DoorsGameConfig>>,
    on_saved: Rc<dyn Fn()>,
) -> gtk4::Popover {
    let popover = gtk4::Popover::new();
    popover.set_autohide(true);
    let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
    vbox.set_margin_top(12);
    vbox.set_margin_bottom(12);
    vbox.set_margin_start(12);
    vbox.set_margin_end(12);

    let cfg_init = cfg_state.borrow().clone();
    let (native_w, native_h, native_hz) = detect_primary_monitor_mode();
    let presets = build_same_aspect_presets(native_w, native_h, native_hz);

    // Use Display Settings switch row
    let use_display_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let use_display_lbl = gtk4::Label::new(Some(&tr("Use Display Settings")));
    use_display_lbl.set_hexpand(true);
    use_display_lbl.set_xalign(0.0);
    let use_display_switch = gtk4::Switch::builder()
        .active(cfg_init.gamescope_use_display)
        .valign(gtk4::Align::Center)
        .build();
    use_display_box.append(&use_display_lbl);
    use_display_box.append(&use_display_switch);

    // Resolution Preset dropdown row
    let mut preset_labels = vec![tr("Custom")];
    for (label, _, _, _) in &presets {
        preset_labels.push(label.clone());
    }
    let preset_refs: Vec<&str> = preset_labels.iter().map(|s| s.as_str()).collect();
    let preset_model = gtk4::StringList::new(&preset_refs);

    let preset_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let preset_lbl = gtk4::Label::new(Some(&tr("Resolution Preset")));
    preset_lbl.set_hexpand(true);
    preset_lbl.set_xalign(0.0);
    let preset_dropdown = gtk4::DropDown::new(Some(preset_model), gtk4::Expression::NONE);
    preset_box.append(&preset_lbl);
    preset_box.append(&preset_dropdown);

    let (init_w, init_h, init_fps) = if cfg_init.gamescope_use_display {
        (native_w, native_h, native_hz)
    } else {
        (
            cfg_init.gamescope_width,
            cfg_init.gamescope_height,
            cfg_init.gamescope_fps,
        )
    };

    let init_preset_idx: u32 = if cfg_init.gamescope_use_display {
        1
    } else if let Some(idx) = presets
        .iter()
        .position(|&(_, pw, ph, phz)| pw == init_w && ph == init_h && phz == init_fps)
    {
        (idx + 1) as u32
    } else {
        0
    };
    preset_dropdown.set_selected(init_preset_idx);

    let w_ph = native_w.to_string();
    let h_ph = native_h.to_string();
    let fps_ph = native_hz.to_string();

    let w_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let w_lbl = gtk4::Label::new(Some(&tr("Width")));
    w_lbl.set_hexpand(true);
    w_lbl.set_xalign(0.0);
    let w_entry = gtk4::Entry::builder()
        .width_chars(7)
        .placeholder_text(&w_ph)
        .text(if init_w > 0 {
            init_w.to_string()
        } else {
            String::new()
        })
        .sensitive(!cfg_init.gamescope_use_display)
        .build();
    w_box.append(&w_lbl);
    w_box.append(&w_entry);

    let h_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let h_lbl = gtk4::Label::new(Some(&tr("Height")));
    h_lbl.set_hexpand(true);
    h_lbl.set_xalign(0.0);
    let h_entry = gtk4::Entry::builder()
        .width_chars(7)
        .placeholder_text(&h_ph)
        .text(if init_h > 0 {
            init_h.to_string()
        } else {
            String::new()
        })
        .sensitive(!cfg_init.gamescope_use_display)
        .build();
    h_box.append(&h_lbl);
    h_box.append(&h_entry);

    let fps_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let fps_lbl = gtk4::Label::new(Some(&tr("FPS Limit")));
    fps_lbl.set_hexpand(true);
    fps_lbl.set_xalign(0.0);
    let fps_entry = gtk4::Entry::builder()
        .width_chars(7)
        .placeholder_text(&fps_ph)
        .text(if init_fps > 0 {
            init_fps.to_string()
        } else {
            String::new()
        })
        .sensitive(!cfg_init.gamescope_use_display)
        .build();
    fps_box.append(&fps_lbl);
    fps_box.append(&fps_entry);

    let fs_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let fs_lbl = gtk4::Label::new(Some(&tr("Fullscreen")));
    fs_lbl.set_hexpand(true);
    fs_lbl.set_xalign(0.0);
    let fs_switch = gtk4::Switch::builder()
        .active(cfg_init.gamescope_fullscreen)
        .valign(gtk4::Align::Center)
        .build();
    fs_box.append(&fs_lbl);
    fs_box.append(&fs_switch);

    let sep = gtk4::Separator::new(gtk4::Orientation::Horizontal);
    sep.set_margin_top(4);

    let done_btn = gtk4::Button::builder()
        .label(&tr("Done"))
        .valign(gtk4::Align::Center)
        .halign(gtk4::Align::End)
        .width_request(80)
        .build();
    done_btn.add_css_class("suggested-action");

    let pop_weak = popover.downgrade();
    done_btn.connect_clicked(move |_| {
        if let Some(p) = pop_weak.upgrade() {
            p.popdown();
        }
    });

    let btn_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    btn_box.set_halign(gtk4::Align::End);
    btn_box.append(&done_btn);

    vbox.append(&use_display_box);
    vbox.append(&preset_box);
    vbox.append(&w_box);
    vbox.append(&h_box);
    vbox.append(&fps_box);
    vbox.append(&fs_box);
    vbox.append(&sep);
    vbox.append(&btn_box);
    popover.set_child(Some(&vbox));

    let updating = Rc::new(Cell::new(false));

    let save_gs = {
        let cfg_state = cfg_state.clone();
        let on_saved = on_saved.clone();
        let w_weak = w_entry.downgrade();
        let h_weak = h_entry.downgrade();
        let fps_weak = fps_entry.downgrade();
        let fs_weak = fs_switch.downgrade();
        let use_disp_weak = use_display_switch.downgrade();
        Rc::new(move || {
            let mut cfg = cfg_state.borrow_mut();
            if let Some(e) = w_weak.upgrade() {
                cfg.gamescope_width = e.text().trim().parse::<u32>().unwrap_or(0);
            }
            if let Some(e) = h_weak.upgrade() {
                cfg.gamescope_height = e.text().trim().parse::<u32>().unwrap_or(0);
            }
            if let Some(e) = fps_weak.upgrade() {
                cfg.gamescope_fps = e.text().trim().parse::<u32>().unwrap_or(0);
            }
            if let Some(sw) = fs_weak.upgrade() {
                cfg.gamescope_fullscreen = sw.is_active();
            }
            if let Some(sw) = use_disp_weak.upgrade() {
                cfg.gamescope_use_display = sw.is_active();
            }
            let cloned = cfg.clone();
            drop(cfg);
            let _ = save_config_and_create_desktop_entry(&cloned);
            on_saved();
        })
    };

    // Sync config immediately if `gamescope_use_display` was enabled and display mode differed
    if cfg_init.gamescope_use_display
        && (cfg_init.gamescope_width != native_w
            || cfg_init.gamescope_height != native_h
            || cfg_init.gamescope_fps != native_hz)
    {
        save_gs();
    }

    {
        let updating = updating.clone();
        let w_weak = w_entry.downgrade();
        let h_weak = h_entry.downgrade();
        let fps_weak = fps_entry.downgrade();
        let dd_weak = preset_dropdown.downgrade();
        let save_gs = save_gs.clone();
        use_display_switch.connect_active_notify(move |sw| {
            if updating.get() {
                return;
            }
            let active = sw.is_active();
            updating.set(true);
            if active {
                if let Some(e) = w_weak.upgrade() {
                    e.set_text(&native_w.to_string());
                    e.set_sensitive(false);
                }
                if let Some(e) = h_weak.upgrade() {
                    e.set_text(&native_h.to_string());
                    e.set_sensitive(false);
                }
                if let Some(e) = fps_weak.upgrade() {
                    e.set_text(&native_hz.to_string());
                    e.set_sensitive(false);
                }
                if let Some(dd) = dd_weak.upgrade() {
                    dd.set_selected(1);
                }
            } else {
                if let Some(e) = w_weak.upgrade() {
                    e.set_sensitive(true);
                }
                if let Some(e) = h_weak.upgrade() {
                    e.set_sensitive(true);
                }
                if let Some(e) = fps_weak.upgrade() {
                    e.set_sensitive(true);
                }
            }
            updating.set(false);
            save_gs();
        });
    }

    {
        let updating = updating.clone();
        let presets_for_dd = presets.clone();
        let w_weak = w_entry.downgrade();
        let h_weak = h_entry.downgrade();
        let fps_weak = fps_entry.downgrade();
        let use_disp_weak = use_display_switch.downgrade();
        let save_gs = save_gs.clone();
        preset_dropdown.connect_selected_notify(move |dd| {
            if updating.get() {
                return;
            }
            updating.set(true);
            let idx = dd.selected() as usize;
            if idx >= 1 {
                if let Some(&(_, pw, ph, phz)) = presets_for_dd.get(idx - 1) {
                    let is_native = idx == 1;
                    if let Some(e) = w_weak.upgrade() {
                        e.set_text(&pw.to_string());
                        e.set_sensitive(!is_native);
                    }
                    if let Some(e) = h_weak.upgrade() {
                        e.set_text(&ph.to_string());
                        e.set_sensitive(!is_native);
                    }
                    if let Some(e) = fps_weak.upgrade() {
                        e.set_text(&phz.to_string());
                        e.set_sensitive(!is_native);
                    }
                    if let Some(sw) = use_disp_weak.upgrade() {
                        sw.set_active(is_native);
                    }
                }
            } else {
                if let Some(sw) = use_disp_weak.upgrade() {
                    sw.set_active(false);
                }
                if let Some(e) = w_weak.upgrade() {
                    e.set_sensitive(true);
                }
                if let Some(e) = h_weak.upgrade() {
                    e.set_sensitive(true);
                }
                if let Some(e) = fps_weak.upgrade() {
                    e.set_sensitive(true);
                }
            }
            updating.set(false);
            save_gs();
        });
    }

    let on_manual_edit = {
        let updating = updating.clone();
        let presets_for_edit = presets.clone();
        let w_weak = w_entry.downgrade();
        let h_weak = h_entry.downgrade();
        let fps_weak = fps_entry.downgrade();
        let dd_weak = preset_dropdown.downgrade();
        let save_gs = save_gs.clone();
        Rc::new(move || {
            if updating.get() {
                return;
            }
            updating.set(true);
            let w_val = w_weak
                .upgrade()
                .and_then(|e| e.text().trim().parse::<u32>().ok())
                .unwrap_or(0);
            let h_val = h_weak
                .upgrade()
                .and_then(|e| e.text().trim().parse::<u32>().ok())
                .unwrap_or(0);
            let fps_val = fps_weak
                .upgrade()
                .and_then(|e| e.text().trim().parse::<u32>().ok())
                .unwrap_or(0);
            let matched = presets_for_edit
                .iter()
                .position(|&(_, pw, ph, phz)| pw == w_val && ph == h_val && phz == fps_val)
                .map(|i| (i + 1) as u32)
                .unwrap_or(0);
            if let Some(dd) = dd_weak.upgrade() {
                dd.set_selected(matched);
            }
            updating.set(false);
            save_gs();
        })
    };

    let s1 = on_manual_edit.clone();
    w_entry.connect_changed(move |_| s1());
    let s2 = on_manual_edit.clone();
    h_entry.connect_changed(move |_| s2());
    let s3 = on_manual_edit.clone();
    fps_entry.connect_changed(move |_| s3());
    let s4 = save_gs.clone();
    fs_switch.connect_active_notify(move |_| s4());

    let key_ctrl = gtk4::EventControllerKey::new();
    let pop_weak2 = popover.downgrade();
    key_ctrl.connect_key_pressed(move |_, keyval, _, _| {
        if keyval == gtk4::gdk::Key::Escape {
            if let Some(p) = pop_weak2.upgrade() {
                p.popdown();
                return glib::Propagation::Stop;
            }
        }
        glib::Propagation::Proceed
    });
    popover.add_controller(key_ctrl);

    popover
}


enum MoveWorkerMessage {
    Progress(MoveProgress),
    Finished(Result<MoveOutcome, String>),
}

/// Check for any interrupted disk moves at startup and prompt the user to resume or clean up.
fn check_and_prompt_pending_moves(parent: &adw::ApplicationWindow, library_container: &gtk4::Box) {
    let pending = load_pending_moves();
    if pending.is_empty() {
        return;
    }
    let queue = Rc::new(RefCell::new(pending));
    prompt_next_pending_move(parent.downgrade(), library_container.downgrade(), queue);
}

fn build_pending_move_card(entry: &PendingMove) -> gtk4::ListBox {
    let list = gtk4::ListBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();

    let row = adw::ActionRow::builder()
        .title(&entry.game_name)
        .subtitle(&format!("→ {}", entry.target_disk_label))
        .build();

    let icon_path = entry.source_dir.join("icon.png");
    let game_icon = if icon_path.exists() {
        let img = gtk4::Image::from_file(&icon_path);
        img.set_pixel_size(32);
        img
    } else {
        let img = gtk4::Image::from_icon_name("application-x-executable-symbolic");
        img.set_pixel_size(28);
        img
    };
    row.add_prefix(&game_icon);

    let disk_icon = gtk4::Image::from_icon_name("drive-harddisk-symbolic");
    disk_icon.set_pixel_size(20);
    disk_icon.add_css_class("dim-label");
    row.add_suffix(&disk_icon);

    list.append(&row);
    list
}

fn prompt_next_pending_move(
    parent_weak: glib::WeakRef<adw::ApplicationWindow>,
    container_weak: glib::WeakRef<gtk4::Box>,
    queue: Rc<RefCell<Vec<PendingMove>>>,
) {
    let Some(parent) = parent_weak.upgrade() else {
        return;
    };
    let next = {
        let mut q = queue.borrow_mut();
        if q.is_empty() {
            return;
        }
        q.remove(0)
    };

    if !are_move_endpoints_available(&next) {
        let card = build_pending_move_card(&next);
        let dialog = adw::AlertDialog::builder()
            .heading(&tr("Incomplete Disk Move"))
            .body(&tr("The source or target disk is currently not mounted. Please reconnect the disk and reopen Doors to resume or cancel."))
            .extra_child(&card)
            .build();
        dialog.add_response("ok", &tr("OK"));
        dialog.set_default_response(Some("ok"));
        dialog.set_close_response("ok");

        let p_next = parent_weak.clone();
        let c_next = container_weak.clone();
        let q_next = queue.clone();
        dialog.choose(&parent, gio::Cancellable::NONE, move |_| {
            prompt_next_pending_move(p_next, c_next, q_next);
        });
        return;
    }

    let card = build_pending_move_card(&next);
    let dialog = adw::AlertDialog::builder()
        .heading(&tr("Incomplete Disk Move"))
        .body(&tr("Resume moving this game from where it left off?"))
        .extra_child(&card)
        .build();
    dialog.add_response("cleanup", &tr("Cancel"));
    dialog.add_response("resume", &tr("Resume"));
    dialog.set_response_appearance("cleanup", adw::ResponseAppearance::Destructive);
    dialog.set_response_appearance("resume", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("resume"));
    dialog.set_close_response("resume");

    let p_next = parent_weak.clone();
    let c_next = container_weak.clone();
    let q_next = queue.clone();
    dialog.choose(&parent, gio::Cancellable::NONE, move |response| {
        if response == "cleanup" {
            let _ = cleanup_pending_move(&next);
            if let (Some(w), Some(c)) = (p_next.upgrade(), c_next.upgrade()) {
                rebuild_library_list(&w, &c);
            }
            prompt_next_pending_move(p_next, c_next, q_next);
        } else if response == "resume" {
            let Some(p_win) = p_next.upgrade() else {
                return;
            };
            let p_done = p_next.clone();
            let c_done = c_next.clone();
            let q_done = q_next.clone();
            present_move_progress_window(
                &p_win,
                next.clone(),
                Rc::new(move |_new_cfg| {
                    if let (Some(w), Some(c)) = (p_done.upgrade(), c_done.upgrade()) {
                        rebuild_library_list(&w, &c);
                    }
                    prompt_next_pending_move(p_done.clone(), c_done.clone(), q_done.clone());
                }),
                Rc::new(move || {
                    if let (Some(w), Some(c)) = (p_next.upgrade(), c_next.upgrade()) {
                        rebuild_library_list(&w, &c);
                    }
                    prompt_next_pending_move(p_next.clone(), c_next.clone(), q_next.clone());
                }),
            );
        }
    });
}

/// Dialog for picking a target disk to move an installed game to.
fn present_move_disk_dialog(
    parent: &impl IsA<gtk4::Window>,
    cfg: DoorsGameConfig,
    on_completed: Rc<dyn Fn(DoorsGameConfig)>,
) {
    let all_disks = discover_disks();
    let current_idx = find_disk_index_for_container(&cfg.container_dir, &all_disks);
    let current_disk_label = current_idx
        .and_then(|i| all_disks.get(i))
        .map(|d| d.label.clone())
        .unwrap_or_else(|| cfg.container_dir.display().to_string());

    let candidate_disks: Vec<_> = all_disks
        .into_iter()
        .enumerate()
        .filter(|(i, _)| Some(*i) != current_idx)
        .map(|(_, d)| d)
        .collect();

    if candidate_disks.is_empty() {
        let alert = adw::AlertDialog::builder()
            .heading(&tr("No Other Disks Found"))
            .body(&tr("Connect or mount another disk to move this game."))
            .build();
        alert.add_response("ok", &tr("OK"));
        alert.set_default_response(Some("ok"));
        alert.set_close_response("ok");
        alert.choose(parent.upcast_ref::<gtk4::Window>(), gio::Cancellable::NONE, |_| {});
        return;
    }

    let dialog = adw::Dialog::builder()
        .title(tr("Move to Another Disk"))
        .content_width(420)
        .build();

    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build();

    let cancel_btn = gtk4::Button::with_label(&tr("Cancel"));
    let move_btn = gtk4::Button::with_label(&tr("Move"));
    move_btn.add_css_class("suggested-action");

    header.pack_start(&cancel_btn);
    header.pack_end(&move_btn);
    toolbar.add_top_bar(&header);

    let content = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(18)
        .margin_top(12)
        .margin_bottom(24)
        .margin_start(18)
        .margin_end(18)
        .build();

    let game_group = adw::PreferencesGroup::new();
    let game_row = adw::ActionRow::builder()
        .title(&cfg.name)
        .subtitle(&format!(
            "{}: {}  •  {}",
            tr("Current Disk"),
            current_disk_label,
            tr("Calculating game size...")
        ))
        .build();
    let game_icon = if let Some(ref icon_path) = cfg.icon_png {
        if icon_path.exists() {
            let img = gtk4::Image::from_file(icon_path);
            img.set_pixel_size(32);
            img
        } else {
            let img = gtk4::Image::from_icon_name("drive-harddisk-symbolic");
            img.set_pixel_size(24);
            img
        }
    } else {
        let img = gtk4::Image::from_icon_name("drive-harddisk-symbolic");
        img.set_pixel_size(24);
        img
    };
    game_row.add_prefix(&game_icon);
    game_group.add(&game_row);
    content.append(&game_group);

    let target_group = adw::PreferencesGroup::builder()
        .title(tr("Target Disk"))
        .build();

    let selected_idx = Rc::new(Cell::new(0usize));
    let mut first_radio: Option<gtk4::CheckButton> = None;

    for (idx, disk) in candidate_disks.iter().enumerate() {
        let radio = gtk4::CheckButton::new();
        radio.set_valign(gtk4::Align::Center);
        if let Some(ref group_leader) = first_radio {
            radio.set_group(Some(group_leader));
        } else {
            radio.set_active(true);
            first_radio = Some(radio.clone());
        }

        let sel_ref = selected_idx.clone();
        radio.connect_toggled(move |rb| {
            if rb.is_active() {
                sel_ref.set(idx);
            }
        });

        let row = adw::ActionRow::builder()
            .title(&disk.label)
            .subtitle(&format!(
                "{} {}",
                format_size_si(disk.free_bytes),
                tr("free")
            ))
            .activatable_widget(&radio)
            .build();

        let disk_icon = gtk4::Image::from_icon_name("drive-harddisk-symbolic");
        disk_icon.set_pixel_size(24);
        row.add_prefix(&disk_icon);
        row.add_suffix(&radio);
        target_group.add(&row);
    }

    content.append(&target_group);

    toolbar.set_content(Some(&content));
    dialog.set_child(Some(&toolbar));

    // Calculate game size in the background and update subtitle
    {
        let (tx, rx) = mpsc::channel::<u64>();
        let src_dir = cfg.container_dir.clone();
        std::thread::spawn(move || {
            let (bytes, _) = calculate_dir_size_and_count(&src_dir);
            let _ = tx.send(bytes);
        });
        let row_weak = game_row.downgrade();
        let disk_lbl = current_disk_label.clone();
        glib::timeout_add_local(Duration::from_millis(80), move || {
            if let Ok(bytes) = rx.try_recv() {
                if let Some(r) = row_weak.upgrade() {
                    r.set_subtitle(&format!(
                        "{}: {}  •  {}: {}",
                        tr("Current Disk"),
                        disk_lbl,
                        tr("Size"),
                        format_size_si(bytes)
                    ));
                }
                return glib::ControlFlow::Break;
            }
            if row_weak.upgrade().is_none() {
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }

    {
        let dlg_weak = dialog.downgrade();
        cancel_btn.connect_clicked(move |_| {
            if let Some(d) = dlg_weak.upgrade() {
                d.close();
            }
        });
    }

    {
        let dlg_weak = dialog.downgrade();
        let parent_win: gtk4::Window = parent.clone().upcast();
        let parent_weak = parent_win.downgrade();
        let candidate_disks = Rc::new(candidate_disks);
        let cfg_clone = cfg.clone();

        move_btn.connect_clicked(move |_| {
            let Some(d) = dlg_weak.upgrade() else {
                return;
            };
            let sel = selected_idx.get();
            let Some(disk) = candidate_disks.get(sel) else {
                return;
            };

            match plan_move(&cfg_clone, disk) {
                Ok(plan) => {
                    d.close();
                    if let Some(p_win) = parent_weak.upgrade() {
                        present_move_progress_window(
                            &p_win,
                            plan,
                            on_completed.clone(),
                            Rc::new(|| {}),
                        );
                    }
                }
                Err(err) => {
                    if let Some(p_win) = parent_weak.upgrade() {
                        let alert = adw::AlertDialog::builder()
                            .heading(&tr("Cannot Move Game"))
                            .body(&err.to_string())
                            .build();
                        alert.add_response("ok", &tr("OK"));
                        alert.set_default_response(Some("ok"));
                        alert.set_close_response("ok");
                        alert.choose(&p_win, gio::Cancellable::NONE, |_| {});
                    }
                }
            }
        });
    }

    dialog.present(Some(parent.upcast_ref::<gtk4::Window>()));
}



/// Modal progress dialog used for both fresh disk moves and startup resume.
fn present_move_progress_window(
    parent: &impl IsA<gtk4::Window>,
    plan: PendingMove,
    on_completed: Rc<dyn Fn(DoorsGameConfig)>,
    on_finished_without_move: Rc<dyn Fn()>,
) {
    let dialog = adw::Dialog::builder()
        .title(tr("Moving Game"))
        .content_width(420)
        .can_close(false)
        .build();

    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::builder()
        .show_end_title_buttons(false)
        .show_start_title_buttons(false)
        .build();

    let cancel_btn = gtk4::Button::with_label(&tr("Cancel"));
    header.pack_end(&cancel_btn);
    toolbar.add_top_bar(&header);

    let content = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(16)
        .margin_top(12)
        .margin_bottom(24)
        .margin_start(18)
        .margin_end(18)
        .build();

    let card = build_pending_move_card(&plan);

    let progress_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(8)
        .build();

    let progress_bar = gtk4::ProgressBar::builder()
        .show_text(true)
        .fraction(0.0)
        .build();

    let status_lbl = gtk4::Label::builder()
        .label(tr("Calculating game size..."))
        .xalign(0.0)
        .wrap(true)
        .css_classes(["dim-label", "caption"])
        .build();

    progress_box.append(&progress_bar);
    progress_box.append(&status_lbl);

    content.append(&card);
    content.append(&progress_box);

    toolbar.set_content(Some(&content));
    dialog.set_child(Some(&toolbar));

    let cancel_flag = Arc::new(AtomicBool::new(false));
    {
        let cancel_flag = cancel_flag.clone();
        let btn_weak = cancel_btn.downgrade();
        let status_weak = status_lbl.downgrade();
        cancel_btn.connect_clicked(move |_| {
            cancel_flag.store(true, Ordering::Relaxed);
            if let Some(b) = btn_weak.upgrade() {
                b.set_sensitive(false);
            }
            if let Some(s) = status_weak.upgrade() {
                s.set_text(&tr("Cancelling..."));
            }
        });
    }

    let (tx, rx) = mpsc::channel::<MoveWorkerMessage>();
    let plan_for_thread = plan.clone();
    let cancel_for_thread = cancel_flag.clone();
    std::thread::spawn(move || {
        let tx_prog = tx.clone();
        let res = execute_move(&plan_for_thread, cancel_for_thread, move |prog| {
            let _ = tx_prog.send(MoveWorkerMessage::Progress(prog));
        });
        match res {
            Ok(MoveOutcome::Cancelled) => {
                let _ = cleanup_pending_move(&plan_for_thread);
                let _ = tx.send(MoveWorkerMessage::Finished(Ok(MoveOutcome::Cancelled)));
            }
            Ok(outcome) => {
                let _ = tx.send(MoveWorkerMessage::Finished(Ok(outcome)));
            }
            Err(err) => {
                let _ = tx.send(MoveWorkerMessage::Finished(Err(err.to_string())));
            }
        }
    });

    let dlg_weak = dialog.downgrade();
    let parent_win: gtk4::Window = parent.clone().upcast();
    let parent_weak = parent_win.downgrade();
    let bar_weak = progress_bar.downgrade();
    let status_weak = status_lbl.downgrade();
    let cancel_weak = cancel_btn.downgrade();

    glib::timeout_add_local(Duration::from_millis(80), move || {
        while let Ok(msg) = rx.try_recv() {
            match msg {
                MoveWorkerMessage::Progress(prog) => {
                    if let Some(bar) = bar_weak.upgrade() {
                        bar.set_fraction(prog.fraction.clamp(0.0, 1.0));
                    }
                    if let Some(s) = status_weak.upgrade() {
                        s.set_text(&prog.message);
                    }
                    if prog.phase == crate::mover::MovePhase::Finalizing {
                        if let Some(b) = cancel_weak.upgrade() {
                            b.set_sensitive(false);
                        }
                    }
                }
                MoveWorkerMessage::Finished(Ok(MoveOutcome::Completed(new_cfg))) => {
                    if let Some(d) = dlg_weak.upgrade() {
                        d.force_close();
                    }
                    on_completed(new_cfg);
                    return glib::ControlFlow::Break;
                }
                MoveWorkerMessage::Finished(Ok(MoveOutcome::Cancelled)) => {
                    if let Some(d) = dlg_weak.upgrade() {
                        d.force_close();
                    }
                    on_finished_without_move();
                    return glib::ControlFlow::Break;
                }
                MoveWorkerMessage::Finished(Err(err)) => {
                    if let Some(d) = dlg_weak.upgrade() {
                        d.force_close();
                    }
                    if let Some(p_win) = parent_weak.upgrade() {
                        let alert = adw::AlertDialog::builder()
                            .heading(&tr("Move Failed"))
                            .body(&err)
                            .build();
                        alert.add_response("ok", &tr("OK"));
                        alert.set_default_response(Some("ok"));
                        alert.set_close_response("ok");
                        let on_fin = on_finished_without_move.clone();
                        alert.choose(&p_win, gio::Cancellable::NONE, move |_| {
                            on_fin();
                        });
                    } else {
                        on_finished_without_move();
                    }
                    return glib::ControlFlow::Break;
                }
            }
        }
        glib::ControlFlow::Continue
    });

    dialog.present(Some(parent.upcast_ref::<gtk4::Window>()));
}


enum DeleteWorkerMessage {
    Progress(f64, usize, usize),
    Finished,
}

/// Asynchronous game deletion dialog with a live percentage progress bar.
fn present_delete_progress_dialog(
    parent: &impl IsA<gtk4::Window>,
    prog: DoorsGameConfig,
    on_done: Rc<dyn Fn()>,
) {
    let dialog = adw::Dialog::builder()
        .title(tr("Deleting Game"))
        .content_width(400)
        .can_close(false)
        .build();

    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build();
    toolbar.add_top_bar(&header);

    let content = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(16)
        .margin_top(12)
        .margin_bottom(24)
        .margin_start(18)
        .margin_end(18)
        .build();

    let list = gtk4::ListBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();

    let row = adw::ActionRow::builder()
        .title(&prog.name)
        .subtitle(&prog.container_dir.display().to_string())
        .build();

    let game_icon = if let Some(ref icon_path) = prog.icon_png {
        if icon_path.exists() {
            let img = gtk4::Image::from_file(icon_path);
            img.set_pixel_size(32);
            img
        } else {
            let img = gtk4::Image::from_icon_name("user-trash-symbolic");
            img.set_pixel_size(24);
            img
        }
    } else {
        let img = gtk4::Image::from_icon_name("user-trash-symbolic");
        img.set_pixel_size(24);
        img
    };
    row.add_prefix(&game_icon);
    list.append(&row);

    let progress_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(8)
        .build();

    let progress_bar = gtk4::ProgressBar::builder()
        .show_text(true)
        .fraction(0.0)
        .build();

    let status_lbl = gtk4::Label::builder()
        .label(tr("Scanning files..."))
        .xalign(0.0)
        .css_classes(["dim-label", "caption"])
        .build();

    progress_box.append(&progress_bar);
    progress_box.append(&status_lbl);

    content.append(&list);
    content.append(&progress_box);

    toolbar.set_content(Some(&content));
    dialog.set_child(Some(&toolbar));

    if running_game_state(&prog.container_dir).is_some() {
        request_stop_game(&prog.container_dir);
    }

    let (tx, rx) = mpsc::channel::<DeleteWorkerMessage>();
    let prog_thread = prog.clone();
    std::thread::spawn(move || {
        remove_desktop_shortcut(&prog_thread);
        let tx_prog = tx.clone();
        let _ = delete_dir_with_progress(&prog_thread.container_dir, move |frac, done, total| {
            let _ = tx_prog.send(DeleteWorkerMessage::Progress(frac, done, total));
        });
        let _ = tx.send(DeleteWorkerMessage::Finished);
    });

    let dlg_weak = dialog.downgrade();
    let bar_weak = progress_bar.downgrade();
    let status_weak = status_lbl.downgrade();
    let deleting_label = tr("Deleting files...");

    glib::timeout_add_local(Duration::from_millis(50), move || {
        while let Ok(msg) = rx.try_recv() {
            match msg {
                DeleteWorkerMessage::Progress(frac, done, total) => {
                    if let Some(bar) = bar_weak.upgrade() {
                        bar.set_fraction(frac.clamp(0.0, 1.0));
                    }
                    if total > 0 {
                        if let Some(s) = status_weak.upgrade() {
                            s.set_text(&format!("{} {} / {}", deleting_label, done, total));
                        }
                    }
                }
                DeleteWorkerMessage::Finished => {
                    if let Some(d) = dlg_weak.upgrade() {
                        d.force_close();
                    }
                    on_done();
                    return glib::ControlFlow::Break;
                }
            }
        }
        glib::ControlFlow::Continue
    });

    dialog.present(Some(parent.upcast_ref::<gtk4::Window>()));
}


/// Import a custom icon from `.exe`/`.dll`/`.ico` (via PE/ICO extraction) or any image
/// (`.png`, `.jpg`, `.webp`, `.svg`, `.bmp`, etc.) via GDK4 Texture and save as `out_png`.
fn import_custom_icon_to_png(source_path: &Path, out_png: &Path) -> anyhow::Result<()> {
    let ext = source_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if matches!(ext.as_str(), "exe" | "dll" | "ico") {
        if let Some(png_bytes) = extract_exe_icon_png_bytes(source_path, None) {
            fs::write(out_png, png_bytes)?;
            return Ok(());
        }
        anyhow::bail!("{}", tr("No icon found in the selected file."));
    }

    let tex = gdk4::Texture::from_filename(source_path)
        .map_err(|e| anyhow::anyhow!("{}: {}", tr("Could not load the selected image."), e))?;
    tex.save_to_png(out_png)
        .map_err(|e| anyhow::anyhow!("{}: {}", tr("Could not save the icon."), e))?;
    Ok(())
}

/// GNOME sheet dialog shown after installation when an installer creates multiple distinct shortcuts.
fn present_shortcut_picker_dialog(
    parent: &impl IsA<gtk4::Window>,
    cfg: DoorsGameConfig,
    candidates: Vec<crate::detector::ShortcutCandidate>,
    on_done: Rc<dyn Fn()>,
) {
    let dialog = adw::Dialog::builder()
        .title(tr("Select Shortcut"))
        .content_width(420)
        .can_close(false)
        .build();

    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build();

    let confirm_btn = gtk4::Button::with_label(&tr("Confirm"));
    confirm_btn.add_css_class("suggested-action");
    header.pack_end(&confirm_btn);
    toolbar.add_top_bar(&header);

    let content = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(16)
        .margin_top(12)
        .margin_bottom(24)
        .margin_start(18)
        .margin_end(18)
        .build();

    let prompt_lbl = gtk4::Label::builder()
        .label(tr("Which shortcut should be used for this installation?"))
        .wrap(true)
        .xalign(0.0)
        .css_classes(["dim-label"])
        .build();
    content.append(&prompt_lbl);

    let group = adw::PreferencesGroup::new();
    let selected_idx = Rc::new(Cell::new(0usize));
    let mut first_radio: Option<gtk4::CheckButton> = None;

    for (idx, cand) in candidates.iter().enumerate() {
        let radio = gtk4::CheckButton::new();
        radio.set_valign(gtk4::Align::Center);
        if let Some(ref leader) = first_radio {
            radio.set_group(Some(leader));
        } else {
            radio.set_active(true);
            first_radio = Some(radio.clone());
        }

        let sel_ref = selected_idx.clone();
        radio.connect_toggled(move |rb| {
            if rb.is_active() {
                sel_ref.set(idx);
            }
        });

        let exe_name = cand
            .target_exe
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let row = adw::ActionRow::builder()
            .title(&cand.title)
            .subtitle(exe_name)
            .activatable_widget(&radio)
            .build();

        let preview = build_exe_preview_image(&cand.icon_source, 32);
        row.add_prefix(&preview);
        row.add_suffix(&radio);
        group.add(&row);
    }

    content.append(&group);
    toolbar.set_content(Some(&content));
    dialog.set_child(Some(&toolbar));

    let dlg_weak = dialog.downgrade();
    let candidates = Rc::new(candidates);
    let cfg_cell = Rc::new(RefCell::new(cfg));
    confirm_btn.connect_clicked(move |_| {
        let sel = selected_idx.get();
        if let Some(chosen) = candidates.get(sel) {
            let mut cfg = cfg_cell.borrow_mut();
            let needs_update = chosen.title != cfg.name || chosen.target_exe != cfg.main_exe;
            if needs_update {
                remove_desktop_shortcut(&cfg);
                cfg.name = chosen.title.clone();
                cfg.slug = crate::detector::slugify(&chosen.title);
                cfg.main_exe = chosen.target_exe.clone();

                let icon_png_path = cfg.container_dir.join("icon.png");
                if extract_exe_icon_to_png(
                    &chosen.icon_source,
                    chosen.target_exe.parent(),
                    &icon_png_path,
                ) {
                    cfg.icon_png = Some(icon_png_path);
                }

                let desired_folder = crate::detector::sanitize_folder_name(&cfg.name);
                let current_folder = cfg
                    .container_dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if desired_folder != current_folder {
                    let _ = cfg.rename_container(&desired_folder);
                }

                let _ = save_config_and_create_desktop_entry(&cfg);
            }
        }
        if let Some(d) = dlg_weak.upgrade() {
            d.force_close();
        }
        on_done();
    });

    dialog.present(Some(parent.upcast_ref::<gtk4::Window>()));
}

/// Modal GNOME dialog to inspect up to the last 512 KB of a launch log file (`last-run.log` / `last-run-old.log`).
fn present_log_viewer_dialog(
    parent: &impl IsA<gtk4::Window>,
    title: &str,
    log_path: PathBuf,
) {
    use std::io::{Read, Seek, SeekFrom};

    const MAX_LOG_BYTES: u64 = 512 * 1024;
    let log_text = fs::File::open(&log_path)
        .ok()
        .map(|mut file| {
            let len = file.metadata().map(|m| m.len()).unwrap_or(0);
            let mut prefix = String::new();
            if len > MAX_LOG_BYTES {
                let _ = file.seek(SeekFrom::Start(len - MAX_LOG_BYTES));
                prefix = format!("... [showing last {}] ...\n\n", format_size_si(MAX_LOG_BYTES));
            }
            let mut buf = Vec::new();
            let _ = file.read_to_end(&mut buf);
            let body = String::from_utf8_lossy(&buf).into_owned();
            format!("{}{}", prefix, body)
        })
        .unwrap_or_else(|| tr("Could not read log file."));

    let dialog = adw::Dialog::builder()
        .title(title)
        .content_width(640)
        .content_height(460)
        .build();

    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();

    let open_btn = gtk4::Button::with_label(&tr("Open"));
    let copy_btn = gtk4::Button::with_label(&tr("Copy"));
    header.pack_start(&open_btn);
    header.pack_end(&copy_btn);
    toolbar.add_top_bar(&header);

    let scrolled = gtk4::ScrolledWindow::builder()
        .vexpand(true)
        .hexpand(true)
        .build();

    let text_view = gtk4::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .wrap_mode(gtk4::WrapMode::WordChar)
        .top_margin(12)
        .bottom_margin(12)
        .left_margin(14)
        .right_margin(14)
        .build();
    text_view.add_css_class("monospace");
    text_view.buffer().set_text(&log_text);

    scrolled.set_child(Some(&text_view));
    toolbar.set_content(Some(&scrolled));
    dialog.set_child(Some(&toolbar));

    {
        let open_path = log_path.clone();
        open_btn.connect_clicked(move |_| {
            let _ = Command::new("xdg-open").arg(&open_path).spawn();
        });
    }

    {
        let tv_weak = text_view.downgrade();
        copy_btn.connect_clicked(move |_| {
            let Some(tv) = tv_weak.upgrade() else {
                return;
            };
            let buf = tv.buffer();
            let text = buf.text(&buf.start_iter(), &buf.end_iter(), false);
            if let Some(display) = gtk4::gdk::Display::default() {
                display.clipboard().set_text(text.as_str());
            }
        });
    }

    dialog.present(Some(parent.upcast_ref::<gtk4::Window>()));
}
