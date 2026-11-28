use crate::desktop::{remove_desktop_shortcut, save_config_and_create_desktop_entry};
use crate::detector::{
    discover_installed_games, find_existing_doors_config, DoorsGameConfig, InstallPlan, SyncMode,
};
use crate::disks::discover_disks;
use crate::i18n::tr;
use crate::icon::{extract_exe_icon_png_bytes, extract_exe_icon_to_png};
use crate::installer::execute_install;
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
use std::sync::{mpsc, Mutex};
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
        std::thread::spawn(move || {
            let _ = child.wait();
            wait_for_prefix_wineserver(&tool_wait, &pfx_dir);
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

    let win_for_about = window.clone();
    about_btn.connect_clicked(move |_| {
        present_about_dialog(&win_for_about);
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

    if disks.len() > 1 {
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

    // 4. "Run after installation" SwitchRow (off by default, switch on the right)
    let run_after_row = adw::SwitchRow::builder()
        .title(tr("Run after installation"))
        .active(false)
        .build();
    let run_icon = gtk4::Image::from_icon_name("media-playback-start-symbolic");
    run_after_row.add_prefix(&run_icon);

    // 5. "Desktop Shortcut" SwitchRow (off by default)
    let desktop_shortcut_row = adw::SwitchRow::builder()
        .title(tr("Desktop Shortcut"))
        .active(false)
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
    let disk_row_clone = disk_row.clone();
    let proton_row_clone = proton_row.clone();
    let umu_row_clone = umu_row.clone();
    let umu_id_clone = umu_matched_id.clone();
    let run_after_clone = run_after_row.clone();
    let desktop_shortcut_clone = desktop_shortcut_row.clone();
    let progress_box_clone = progress_box.clone();
    let progress_bar_clone = progress_bar.clone();
    let status_label_clone = status_label.clone();

    let on_installed_for_click = on_installed.clone();
    install_btn.connect_clicked(move |btn| {
        let on_installed_clone = on_installed_for_click.clone();
        let disk_idx = disk_row_clone.selected() as usize;
        let proton_idx = proton_row_clone.selected() as usize;
        let run_after = run_after_clone.is_active();
        let create_desktop = desktop_shortcut_clone.is_active();
        let use_umu = umu_row_clone.as_ref().map(|r| r.is_active()).unwrap_or(false);
        let umu_id = if use_umu { umu_id_clone.clone() } else { None };

        let Some(selected_disk) = disks.get(disk_idx).cloned() else {
            return;
        };
        let Some(selected_proton) = protons.get(proton_idx).cloned() else {
            return;
        };

        btn.set_visible(false);
        if let Some(ref r) = umu_row_clone {
            r.set_sensitive(false);
        }
        run_after_clone.set_sensitive(false);
        desktop_shortcut_clone.set_sensitive(false);
        disk_row_clone.set_sensitive(false);
        proton_row_clone.set_sensitive(false);
        progress_box_clone.set_visible(true);
        progress_bar_clone.set_fraction(0.02);
        status_label_clone.set_text(&tr("Starting..."));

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

        let progress_bar_ui = progress_bar_clone.clone();
        let status_label_ui = status_label_clone.clone();
        let btn_ui = btn.clone();
        let umu_row_ui = umu_row_clone.clone();
        let run_after_ui = run_after_clone.clone();
        let desktop_shortcut_ui = desktop_shortcut_clone.clone();
        let disk_row_ui = disk_row_clone.clone();
        let proton_row_ui = proton_row_clone.clone();
        let win_weak = window_weak.clone();

        glib::timeout_add_local(Duration::from_millis(50), move || {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    WorkerMessage::Progress(frac, text) => {
                        progress_bar_ui.set_fraction(frac.clamp(0.0, 1.0));
                        progress_bar_ui.set_text(Some(&format!("{:.0}%", frac * 100.0)));
                        status_label_ui.set_text(&text);
                    }
                    WorkerMessage::Finished(Ok(_cfg)) => {
                        progress_bar_ui.set_fraction(1.0);
                        status_label_ui.set_text(&tr("Completed!"));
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
                        status_label_ui.set_text(&format!("{} {}", tr("Error:"), err_msg));
                        btn_ui.set_visible(true);
                        if let Some(ref r) = umu_row_ui {
                            r.set_sensitive(true);
                        }
                        run_after_ui.set_sensitive(true);
                        desktop_shortcut_ui.set_sensitive(true);
                        disk_row_ui.set_sensitive(true);
                        proton_row_ui.set_sensitive(true);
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
        .version("0.5 Beta")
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

    let win_for_about = window.clone();
    about_btn.connect_clicked(move |_| {
        present_about_dialog(&win_for_about);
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
        let win_for_search = window.clone();
        let cont_for_search = content_holder.clone();
        let title_stack_for_search = title_stack.clone();
        search_entry.connect_search_changed(move |entry| {
            if entry.text().is_empty()
                && title_stack_for_search.visible_child_name().as_deref() == Some("search")
            {
                title_stack_for_search.set_visible_child_name("switcher");
            }
            rebuild_library_list(&win_for_search, &cont_for_search.borrow());
        });
    }

    {
        let title_stack_for_stop = title_stack.clone();
        search_entry.connect_stop_search(move |entry| {
            entry.set_text("");
            title_stack_for_stop.set_visible_child_name("switcher");
        });
    }

    {
        let key_ctrl = gtk4::EventControllerKey::new();
        key_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let title_stack_for_key = title_stack.clone();
        let search_entry_for_key = search_entry.clone();
        let view_stack_for_key = view_stack.clone();
        key_ctrl.connect_key_pressed(move |_, keyval, _, state| {
            let in_search = title_stack_for_key.visible_child_name().as_deref() == Some("search");
            if keyval == gtk4::gdk::Key::Escape && in_search {
                search_entry_for_key.set_text("");
                title_stack_for_key.set_visible_child_name("switcher");
                return glib::Propagation::Stop;
            }

            if state.contains(gtk4::gdk::ModifierType::CONTROL_MASK)
                && (keyval == gtk4::gdk::Key::f || keyval == gtk4::gdk::Key::F)
            {
                view_stack_for_key.set_visible_child_name("games");
                title_stack_for_key.set_visible_child_name("search");
                search_entry_for_key.grab_focus();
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
                        view_stack_for_key.set_visible_child_name("games");
                        title_stack_for_key.set_visible_child_name("search");
                        search_entry_for_key.set_text(&ch.to_string());
                        search_entry_for_key.grab_focus();
                        search_entry_for_key.set_position(-1);
                        return glib::Propagation::Stop;
                    }
                }
            }

            glib::Propagation::Proceed
        });
        window.add_controller(key_ctrl);
    }

    {
        let win_for_hidden = window.clone();
        let cont_for_hidden = content_holder.clone();
        show_hidden_btn.connect_toggled(move |_| {
            rebuild_library_list(&win_for_hidden, &cont_for_hidden.borrow());
        });
    }

    let app_clone = app.clone();
    let window_clone = window.clone();
    let container_clone = content_holder.clone();
    let stack_clone = view_stack.clone();

    add_btn.connect_clicked(move |_| {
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
        let win_for_install = window_clone.clone();
        let cont_for_install = container_clone.clone();
        let stack_for_install = stack_clone.clone();

        dialog.open(
            Some(&window_clone),
            gio::Cancellable::NONE,
            move |res| {
                if let Ok(file) = res {
                    if let Some(path) = file.path() {
                        let w = win_for_install.clone();
                        let c = cont_for_install.clone();
                        let s = stack_for_install.clone();
                        present_install_window(
                            &app_inner,
                            path,
                            Some(Rc::new(move || {
                                s.set_visible_child_name("games");
                                rebuild_library_list(&w, &c.borrow());
                            })),
                        );
                    }
                }
            },
        );
    });

    rebuild_library_list(&window, &content_holder.borrow());
    window.present();
}

fn rebuild_library_list(parent_win: &adw::ApplicationWindow, container: &gtk4::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }

    let disks = discover_disks();
    let protons = discover_proton_tools();
    let show_hidden = is_show_hidden_active(parent_win);
    let search_query = library_search_query(parent_win).trim().to_lowercase();
    let programs: Vec<DoorsGameConfig> = discover_installed_games(&disks)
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
        .maximum_size(600)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();

    let group = adw::PreferencesGroup::builder()
        .title(tr("Installed Games"))
        .build();

    for prog in programs {
        let subtitle = format!(
            "{} • {}",
            prog.proton_name,
            prog.container_dir.display()
        );
        let row = adw::ActionRow::builder()
            .title(&prog.name)
            .subtitle(&subtitle)
            .build();

        // Game icon
        let img = if let Some(ref icon_path) = prog.icon_png {
            if icon_path.is_file() {
                gtk4::Image::from_file(icon_path)
            } else {
                gtk4::Image::from_icon_name("input-gaming-symbolic")
            }
        } else {
            gtk4::Image::from_icon_name("input-gaming-symbolic")
        };
        img.set_pixel_size(40);
        row.add_prefix(&img);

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
        let parent_win_clone = parent_win.clone();
        let container_for_settings = container.clone();
        settings_btn.connect_clicked(move |_| {
            let p_win = parent_win_clone.clone();
            let c_box = container_for_settings.clone();
            present_program_settings_window(
                &parent_win_clone,
                prog_settings.clone(),
                Rc::new(move || {
                    rebuild_library_list(&p_win, &c_box);
                }),
            );
        });

        // Delete button
        let del_btn = gtk4::Button::from_icon_name("user-trash-symbolic");
        del_btn.add_css_class("flat");
        del_btn.set_valign(gtk4::Align::Center);
        del_btn.set_tooltip_text(Some(&tr("Delete Game and Prefix")));

        let prog_del = prog.clone();
        let parent_win_del = parent_win.clone();
        let container_clone = container.clone();
        del_btn.connect_clicked(move |_| {
            let body_text = format!(
                "\"{}\"\n\n{}",
                prog_del.name,
                tr("Are you sure you want to delete this game and its prefix?")
            );
            let dialog = adw::AlertDialog::builder()
                .heading(&tr("Delete Game?"))
                .body(&body_text)
                .build();
            dialog.add_response("cancel", &tr("Cancel"));
            dialog.add_response("delete", &tr("Delete"));
            dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
            dialog.set_default_response(Some("cancel"));
            dialog.set_close_response("cancel");

            let prog = prog_del.clone();
            let parent_win = parent_win_del.clone();
            let container = container_clone.clone();
            dialog.choose(&parent_win_del, gio::Cancellable::NONE, move |response| {
                if response == "delete" {
                    if running_game_state(&prog.container_dir).is_some() {
                        request_stop_game(&prog.container_dir);
                    }
                    remove_desktop_shortcut(&prog);
                    let _ = fs::remove_dir_all(&prog.container_dir);
                    rebuild_library_list(&parent_win, &container);
                }
            });
        });

        row.add_suffix(&run_btn);
        row.add_suffix(&settings_btn);
        row.add_suffix(&del_btn);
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

    for runner in ManagedProton::ALL {
        let row = adw::ActionRow::builder()
            .title(runner.display_name())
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

        let refresh_row = {
            let row_weak = row_weak.clone();
            let btn_weak = btn_weak.clone();
            let spinner_weak = spinner_weak.clone();
            let label_weak = label_weak.clone();
            Rc::new(move || {
                let Some(row) = row_weak.upgrade() else { return; };
                let Some(btn) = btn_weak.upgrade() else { return; };
                let Some(spin) = spinner_weak.upgrade() else { return; };
                let Some(lbl) = label_weak.upgrade() else { return; };

                spin.stop();
                spin.set_visible(false);
                lbl.set_visible(false);
                btn.set_sensitive(true);

                if let Some((ver, _)) = runner.installed_version() {
                    row.set_subtitle(&format!("{}: {}", tr("Installed:"), ver));
                    btn.set_label(&tr("Delete"));
                    btn.remove_css_class("suggested-action");
                    btn.add_css_class("destructive-action");
                } else {
                    let steam_ver = crate::proton::discover_proton_tools()
                        .into_iter()
                        .find(|t| runner.matches_folder_name(&t.name) && t.name.contains("(Steam)"))
                        .map(|t| t.name);

                    if let Some(s_name) = steam_ver {
                        let clean_steam_name = s_name.trim_end_matches(" (Steam)");
                        row.set_subtitle(&format!("{} ({})", tr("Already installed in Steam"), clean_steam_name));
                    } else {
                        row.set_subtitle(&tr("Not installed"));
                    }
                    btn.set_label(&tr("Install"));
                    btn.remove_css_class("destructive-action");
                    btn.add_css_class("suggested-action");
                }
            })
        };

        refresh_row();

        let parent_win_del = parent_win.clone();
        let refresh_for_click = refresh_row.clone();
        action_btn.connect_clicked(move |btn| {
            if let Some((ver, _)) = runner.installed_version() {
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
                dialog.choose(&parent_win_del, gio::Cancellable::NONE, move |resp| {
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

    clamp.set_child(Some(&group));
    scrolled.set_child(Some(&clamp));
    container.append(&scrolled);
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

    let slr_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.steam_runtime && slr_can_enable)
        .sensitive(slr_can_enable)
        .build();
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

    runner_group.add(&name_row);
    runner_group.add(&folder_row);
    runner_group.add(&desktop_shortcut_row);
    runner_group.add(&hide_game_row);
    runner_group.add(&proton_row);
    runner_group.add(&slr_row);
    runner_group.add(&main_exe_row);
    runner_group.add(&args_row);
    runner_group.add(&sync_row);
    content_box.append(&runner_group);

    // --- Group 2: Display & Performance ---
    let perf_group = adw::PreferencesGroup::builder()
        .title(tr("Display & Performance"))
        .build();

    // Native Wayland SwitchRow
    let wayland_row = adw::SwitchRow::builder()
        .title(tr("Native Wayland"))
        .subtitle(tr("Force running directly on Wayland instead of Xwayland."))
        .active(loaded_cfg.wayland)
        .build();

    // High Dynamic Range (HDR) SwitchRow
    let hdr_row = adw::SwitchRow::builder()
        .title(tr("High Dynamic Range"))
        .subtitle(tr("Expose HDR using DXVK. Requires native Wayland or Gamescope. Older NVIDIA drivers also need HdrWsi and ENABLE_HDR_WSI=1."))
        .active(loaded_cfg.hdr)
        .build();

    // Discrete GPU SwitchRow
    let dgpu_row = adw::SwitchRow::builder()
        .title(tr("Use Discrete GPU"))
        .subtitle(tr("Prefer dedicated NVIDIA/AMD graphics card over integrated GPU."))
        .active(loaded_cfg.discrete_gpu)
        .build();

    // NVIDIA DLSS / NVAPI SwitchRow
    let nvapi_row = adw::SwitchRow::builder()
        .title(tr("NVIDIA DLSS / NVAPI"))
        .subtitle(tr("Enable NVAPI, DLSS, and Reflex support (PROTON_ENABLE_NVAPI=1)."))
        .active(loaded_cfg.nvapi)
        .build();

    // AMD FSR row with gear button and switch
    let fsr_row = adw::ActionRow::builder()
        .title(tr("AMD FidelityFX Super Resolution (FSR)"))
        .subtitle(tr("Enable fullscreen FSR upscaling in supported Proton builds."))
        .build();

    let fsr_gear_btn = gtk4::MenuButton::builder()
        .icon_name("emblem-system-symbolic")
        .valign(gtk4::Align::Center)
        .build();
    fsr_gear_btn.add_css_class("flat");

    let fsr4_main_warn = gtk4::Image::from_icon_name("dialog-warning-symbolic");
    fsr4_main_warn.set_tooltip_text(Some(&tr("FSR 4 officially requires an AMD Radeon RX 6000 series or newer GPU (RDNA 2+). Older AMD, NVIDIA, or Intel GPUs are not officially supported.")));
    fsr4_main_warn.set_valign(gtk4::Align::Center);
    fsr4_main_warn.set_visible(!has_fsr4_supported_gpu() && loaded_cfg.fsr4);

    let fsr4_warn_weak = fsr4_main_warn.downgrade();
    let fsr_popover = build_fsr_popover(
        cfg_state.clone(),
        on_saved.clone(),
        Some(Rc::new(move |active| {
            if let Some(w) = fsr4_warn_weak.upgrade() {
                w.set_visible(!has_fsr4_supported_gpu() && active);
            }
        })),
    );
    fsr_gear_btn.set_popover(Some(&fsr_popover));

    let fsr_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.fsr)
        .build();

    fsr_row.add_suffix(&fsr_gear_btn);
    fsr_row.add_suffix(&fsr_switch);
    fsr_row.add_suffix(&fsr4_main_warn);
    fsr_row.set_activatable_widget(Some(&fsr_switch));

    // Ray Tracing (DXR) row
    let rt_row = adw::ActionRow::builder()
        .title(tr("Ray Tracing (DXR)"))
        .subtitle(tr("Enable DirectX Raytracing support in supported DirectX 12 games."))
        .build();
    let rt_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.ray_tracing)
        .build();
    rt_row.add_suffix(&rt_switch);
    rt_row.set_activatable_widget(Some(&rt_switch));

    // DXVK Async row
    let async_row = adw::ActionRow::builder()
        .title(tr("DXVK Async (Async Shaders)"))
        .subtitle(tr("Eliminate shader compilation stutter in DirectX 9/10/11 games using dxvk-gplasync."))
        .build();
    let async_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.dxvk_async)
        .build();
    async_row.add_suffix(&async_switch);
    async_row.set_activatable_widget(Some(&async_switch));

    // vkBasalt row
    let vkbasalt_installed = has_vkbasalt();
    let vkbasalt_row = adw::ActionRow::builder()
        .title("vkBasalt")
        .subtitle(tr("Enable Vulkan post-processing and sharpening layer."))
        .build();
    let vkbasalt_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.vkbasalt && vkbasalt_installed)
        .sensitive(vkbasalt_installed)
        .build();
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
    let gamemode_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.gamemode && gamemode_installed)
        .sensitive(gamemode_installed)
        .build();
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
    let mangohud_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.mangohud && mangohud_installed)
        .sensitive(mangohud_installed)
        .build();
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
    let dxvk_hud_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.dxvk_hud)
        .build();
    dxvk_hud_row.add_suffix(&dxvk_hud_switch);
    dxvk_hud_row.set_activatable_widget(Some(&dxvk_hud_switch));

    // Gamescope row
    let gamescope_installed = has_host_binary("gamescope");
    let gamescope_row = adw::ActionRow::builder()
        .title("Gamescope")
        .subtitle(tr("Manage how games are displayed on screen using Gamescope."))
        .build();

    let gs_gear_btn = gtk4::MenuButton::builder()
        .icon_name("emblem-system-symbolic")
        .valign(gtk4::Align::Center)
        .sensitive(gamescope_installed)
        .build();
    gs_gear_btn.add_css_class("flat");

    let gs_popover = build_gamescope_popover(cfg_state.clone(), on_saved.clone());
    gs_gear_btn.set_popover(Some(&gs_popover));

    let gamescope_switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .active(loaded_cfg.gamescope && gamescope_installed)
        .sensitive(gamescope_installed)
        .build();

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

    // Helper closure to save config
    let save_now = {
        let cfg_state = cfg_state.clone();
        let on_saved = on_saved.clone();
        Rc::new(move || {
            let cfg = cfg_state.borrow().clone();
            let _ = save_config_and_create_desktop_entry(&cfg);
            on_saved();
        })
    };

    // Change Main .exe button handler
    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        let main_exe_row_clone = main_exe_row.clone();
        let win_clone = win.clone();
        change_exe_btn.connect_clicked(move |_| {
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
            let row_inner = main_exe_row_clone.clone();
            dialog.open(Some(&win_clone), gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res {
                    if let Some(new_exe) = file.path() {
                        let mut cfg = cfg_inner.borrow_mut();
                        cfg.main_exe = new_exe.clone();
                        let icon_png_path = cfg.container_dir.join("icon.png");
                        if extract_exe_icon_to_png(&new_exe, new_exe.parent(), &icon_png_path) {
                            cfg.icon_png = Some(icon_png_path);
                        }
                        if let Some(fname) = new_exe.file_name().and_then(|s| s.to_str()) {
                            row_inner.set_subtitle(fname);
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

    // Run .exe in Prefix handler
    {
        let cfg_state = cfg_state.clone();
        let protons_clone = protons.clone();
        let win_clone = win.clone();
        run_in_pfx_btn.connect_clicked(move |_| {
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
            dialog.open(Some(&win_clone), gio::Cancellable::NONE, move |res| {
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
        let nav_view_clone = nav_view.clone();
        let cfg_state = cfg_state.clone();
        let protons_clone = protons.clone();
        let save_now = save_now.clone();
        deps_row.connect_activated(move |_| {
            let page = build_dependencies_page(
                cfg_state.clone(),
                protons_clone.clone(),
                save_now.clone(),
            );
            nav_view_clone.push(&page);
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
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        slr_switch.connect_state_set(move |_, state| {
            cfg_state.borrow_mut().steam_runtime = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        args_row.connect_changed(move |entry| {
            cfg_state.borrow_mut().launch_args = entry.text().to_string();
            save_now();
        });
    }

    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        sync_row.connect_selected_notify(move |row| {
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
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        wayland_row.connect_active_notify(move |row| {
            cfg_state.borrow_mut().wayland = row.is_active();
            save_now();
        });
    }

    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        hdr_row.connect_active_notify(move |row| {
            cfg_state.borrow_mut().hdr = row.is_active();
            save_now();
        });
    }

    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        dgpu_row.connect_active_notify(move |row| {
            cfg_state.borrow_mut().discrete_gpu = row.is_active();
            save_now();
        });
    }

    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        nvapi_row.connect_active_notify(move |row| {
            cfg_state.borrow_mut().nvapi = row.is_active();
            save_now();
        });
    }

    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        fsr_switch.connect_state_set(move |_, state| {
            cfg_state.borrow_mut().fsr = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        rt_switch.connect_state_set(move |_, state| {
            cfg_state.borrow_mut().ray_tracing = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        async_switch.connect_state_set(move |_, state| {
            cfg_state.borrow_mut().dxvk_async = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        vkbasalt_switch.connect_state_set(move |_, state| {
            cfg_state.borrow_mut().vkbasalt = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        gamemode_switch.connect_state_set(move |_, state| {
            cfg_state.borrow_mut().gamemode = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        mangohud_switch.connect_state_set(move |_, state| {
            cfg_state.borrow_mut().mangohud = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        dxvk_hud_switch.connect_state_set(move |_, state| {
            cfg_state.borrow_mut().dxvk_hud = state;
            save_now();
            glib::Propagation::Proceed
        });
    }

    {
        let cfg_state = cfg_state.clone();
        let save_now = save_now.clone();
        gamescope_switch.connect_state_set(move |_, state| {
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
                        row.set_text(&actual);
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
        let name_row_close = name_row.clone();
        let folder_row_close = folder_row.clone();
        win.connect_close_request(move |_| {
            apply_name(&name_row_close.text());
            apply_folder(&folder_row_close.text());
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

    let mut filterable_rows: Vec<(bool, String, adw::ActionRow)> = Vec::new();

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
        filterable_rows.push((pkg.popular, search_haystack, row));
    }

    groups_box.append(&popular_group);
    groups_box.append(&more_group);
    groups_box.append(&empty_status);

    {
        let pop_clone = popular_group.clone();
        let more_clone = more_group.clone();
        let empty_clone = empty_status.clone();
        search_entry.connect_search_changed(move |entry| {
            let query = entry.text().trim().to_lowercase();
            let mut pop_visible = 0usize;
            let mut more_visible = 0usize;

            for (is_pop, haystack, row) in &filterable_rows {
                let matched = query.is_empty() || haystack.contains(&query);
                row.set_visible(matched);
                if matched {
                    if *is_pop {
                        pop_visible += 1;
                    } else {
                        more_visible += 1;
                    }
                }
            }

            pop_clone.set_visible(pop_visible > 0);
            more_clone.set_visible(more_visible > 0);
            empty_clone.set_visible(pop_visible == 0 && more_visible == 0);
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

/// Popover attached to the FSR gear icon (`⚙`) for quality mode, sharpness strength, and FSR 4 upgrade.
fn build_fsr_popover(
    cfg_state: Rc<RefCell<DoorsGameConfig>>,
    on_saved: Rc<dyn Fn()>,
    on_fsr4_changed: Option<Rc<dyn Fn(bool)>>,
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

    // 3. FSR 4 Upgrade Switch
    let fsr4_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
    fsr4_box.set_margin_top(4);
    let fsr4_text_box = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    fsr4_text_box.set_hexpand(true);

    let fsr4_lbl = gtk4::Label::new(Some(&tr("FSR 4 Upgrade")));
    fsr4_lbl.set_xalign(0.0);
    fsr4_lbl.add_css_class("heading");

    let fsr4_sub = gtk4::Label::new(Some(&tr("Force FSR 4 upgrade in supported games and Proton builds.")));
    fsr4_sub.set_xalign(0.0);
    fsr4_sub.set_wrap(true);
    fsr4_sub.set_max_width_chars(26);
    fsr4_sub.add_css_class("dim-label");
    fsr4_sub.add_css_class("caption");

    fsr4_text_box.append(&fsr4_lbl);
    fsr4_text_box.append(&fsr4_sub);

    let fsr4_switch = gtk4::Switch::builder()
        .active(cfg_init.fsr4)
        .valign(gtk4::Align::Center)
        .build();

    fsr4_box.append(&fsr4_text_box);
    fsr4_box.append(&fsr4_switch);

    if !has_fsr4_supported_gpu() {
        let warn_icon = gtk4::Image::from_icon_name("dialog-warning-symbolic");
        warn_icon.set_tooltip_text(Some(&tr("FSR 4 officially requires an AMD Radeon RX 6000 series or newer GPU (RDNA 2+). Older AMD, NVIDIA, or Intel GPUs are not officially supported.")));
        warn_icon.set_valign(gtk4::Align::Center);
        fsr4_box.append(&warn_icon);
    }

    // 4. Separator & Done Button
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
    vbox.append(&fsr4_box);
    vbox.append(&sep);
    vbox.append(&btn_box);
    popover.set_child(Some(&vbox));

    let save_fsr = {
        let cfg_state = cfg_state.clone();
        let on_saved = on_saved.clone();
        let radios = radios.clone();
        let scale = scale.clone();
        let fsr4_switch = fsr4_switch.clone();
        Rc::new(move || {
            let mut cfg = cfg_state.borrow_mut();
            for (mode_val, r) in &radios {
                if r.is_active() {
                    cfg.fsr_mode = mode_val.clone();
                    break;
                }
            }
            cfg.fsr_strength = scale.value().round() as u32;
            cfg.fsr4 = fsr4_switch.is_active();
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

    let s_fsr4 = save_fsr.clone();
    let fsr4_cb = on_fsr4_changed.clone();
    fsr4_switch.connect_state_set(move |_, state| {
        s_fsr4();
        if let Some(ref cb) = fsr4_cb {
            cb(state);
        }
        glib::Propagation::Proceed
    });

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
        let w_entry = w_entry.clone();
        let h_entry = h_entry.clone();
        let fps_entry = fps_entry.clone();
        let fs_switch = fs_switch.clone();
        let use_display_switch = use_display_switch.clone();
        Rc::new(move || {
            let mut cfg = cfg_state.borrow_mut();
            cfg.gamescope_width = w_entry.text().trim().parse::<u32>().unwrap_or(0);
            cfg.gamescope_height = h_entry.text().trim().parse::<u32>().unwrap_or(0);
            cfg.gamescope_fps = fps_entry.text().trim().parse::<u32>().unwrap_or(0);
            cfg.gamescope_fullscreen = fs_switch.is_active();
            cfg.gamescope_use_display = use_display_switch.is_active();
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
        let w_entry = w_entry.clone();
        let h_entry = h_entry.clone();
        let fps_entry = fps_entry.clone();
        let preset_dropdown = preset_dropdown.clone();
        let save_gs = save_gs.clone();
        use_display_switch.connect_state_set(move |_, active| {
            if updating.get() {
                return glib::Propagation::Proceed;
            }
            updating.set(true);
            if active {
                w_entry.set_text(&native_w.to_string());
                h_entry.set_text(&native_h.to_string());
                fps_entry.set_text(&native_hz.to_string());
                w_entry.set_sensitive(false);
                h_entry.set_sensitive(false);
                fps_entry.set_sensitive(false);
                preset_dropdown.set_selected(1);
            } else {
                w_entry.set_sensitive(true);
                h_entry.set_sensitive(true);
                fps_entry.set_sensitive(true);
            }
            updating.set(false);
            save_gs();
            glib::Propagation::Proceed
        });
    }

    {
        let updating = updating.clone();
        let presets_for_dd = presets.clone();
        let w_entry = w_entry.clone();
        let h_entry = h_entry.clone();
        let fps_entry = fps_entry.clone();
        let use_display_switch = use_display_switch.clone();
        let save_gs = save_gs.clone();
        preset_dropdown.connect_selected_notify(move |dd| {
            if updating.get() {
                return;
            }
            updating.set(true);
            let idx = dd.selected() as usize;
            if idx >= 1 {
                if let Some(&(_, pw, ph, phz)) = presets_for_dd.get(idx - 1) {
                    w_entry.set_text(&pw.to_string());
                    h_entry.set_text(&ph.to_string());
                    fps_entry.set_text(&phz.to_string());
                    let is_native = idx == 1;
                    use_display_switch.set_active(is_native);
                    w_entry.set_sensitive(!is_native);
                    h_entry.set_sensitive(!is_native);
                    fps_entry.set_sensitive(!is_native);
                }
            } else {
                use_display_switch.set_active(false);
                w_entry.set_sensitive(true);
                h_entry.set_sensitive(true);
                fps_entry.set_sensitive(true);
            }
            updating.set(false);
            save_gs();
        });
    }

    let on_manual_edit = {
        let updating = updating.clone();
        let presets_for_edit = presets.clone();
        let w_entry = w_entry.clone();
        let h_entry = h_entry.clone();
        let fps_entry = fps_entry.clone();
        let preset_dropdown = preset_dropdown.clone();
        let save_gs = save_gs.clone();
        Rc::new(move || {
            if updating.get() {
                return;
            }
            updating.set(true);
            let w_val = w_entry.text().trim().parse::<u32>().unwrap_or(0);
            let h_val = h_entry.text().trim().parse::<u32>().unwrap_or(0);
            let fps_val = fps_entry.text().trim().parse::<u32>().unwrap_or(0);
            let matched = presets_for_edit
                .iter()
                .position(|&(_, pw, ph, phz)| pw == w_val && ph == h_val && phz == fps_val)
                .map(|i| (i + 1) as u32)
                .unwrap_or(0);
            preset_dropdown.set_selected(matched);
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
    fs_switch.connect_state_set(move |_, _| {
        s4();
        glib::Propagation::Proceed
    });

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
