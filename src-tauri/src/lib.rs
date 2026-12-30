mod server;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tauri::{
    menu::{CheckMenuItemBuilder, Menu, MenuItemBuilder, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent,
};

fn show_and_focus(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    app.exit(0);
}

#[tauri::command]
fn minimize_app(app: AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.hide();
    }
}

pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![quit_app, minimize_app])
        .setup(|app| {
            let cache_dir = app
                .path()
                .app_cache_dir()
                .unwrap_or_else(|_| std::env::temp_dir().join("wraeclast-terminal-cache"));
            let _ = std::fs::create_dir_all(&cache_dir);

            let data_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| cache_dir.clone());
            let _ = std::fs::create_dir_all(&data_dir);

            let (port, server_state) = server::start_embedded_server(cache_dir, data_dir);
            let url = tauri::Url::parse(&format!("http://127.0.0.1:{}/", port))
                .expect("valid localhost URL");

            let _window = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url))
                .title("Wraeclast Terminal — PoE 2")
                .inner_size(1280.0, 920.0)
                .min_inner_size(420.0, 640.0)
                .resizable(true)
                .build()?;

            // System tray menu with Always-on-Top, OTA Check, Rollback & Cache controls
            let show_item =
                MenuItemBuilder::with_id("show", "Show / Focus Window").build(app)?;
            let aot_item = CheckMenuItemBuilder::with_id("always_on_top", "Always on Top")
                .checked(false)
                .build(app)?;
            let check_update_item =
                MenuItemBuilder::with_id("check_updates", "Check for UI Updates...").build(app)?;
            let rollback_item =
                MenuItemBuilder::with_id("rollback_ui", "Rollback UI to Built-in").build(app)?;
            let clear_item =
                MenuItemBuilder::with_id("clear_cache", "Clear API Cache").build(app)?;
            let sep = PredefinedMenuItem::separator(app)?;
            let quit_item =
                MenuItemBuilder::with_id("quit", "Quit Wraeclast Terminal").build(app)?;

            let tray_menu = Menu::with_items(
                app,
                &[
                    &show_item,
                    &aot_item,
                    &check_update_item,
                    &rollback_item,
                    &clear_item,
                    &sep,
                    &quit_item,
                ],
            )?;

            let aot_flag = Arc::new(AtomicBool::new(false));
            let aot_flag_menu = aot_flag.clone();
            let aot_item_menu = aot_item.clone();
            let state_menu = server_state.clone();

            let mut tray_builder = TrayIconBuilder::new()
                .tooltip("Wraeclast Terminal — PoE 2")
                .menu(&tray_menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "show" => show_and_focus(app),
                    "always_on_top" => {
                        let next = !aot_flag_menu.load(Ordering::Relaxed);
                        aot_flag_menu.store(next, Ordering::Relaxed);
                        let _ = aot_item_menu.set_checked(next);
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.set_always_on_top(next);
                        }
                    }
                    "check_updates" => {
                        show_and_focus(app);
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.eval("window.__wtOtaCheck && window.__wtOtaCheck(true);");
                        }
                    }
                    "rollback_ui" => {
                        state_menu.rollback_ota_sync();
                        show_and_focus(app);
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.eval("window.location.reload();");
                        }
                    }
                    "clear_cache" => {
                        state_menu.clear_mem_cache();
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_and_focus(tray.app_handle());
                    }
                });

            if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
            }
            let _tray = tray_builder.build(app)?;

            // Global hotkey: Ctrl+Shift+D (Windows) / Cmd+Shift+D (macOS)
            #[cfg(desktop)]
            {
                use tauri_plugin_global_shortcut::ShortcutState;
                if let Ok(builder) = tauri_plugin_global_shortcut::Builder::new()
                    .with_shortcuts(["CommandOrControl+Shift+D"])
                {
                    let plugin = builder
                        .with_handler(|app, _shortcut, event| {
                            if event.state == ShortcutState::Pressed {
                                show_and_focus(app);
                            }
                        })
                        .build();
                    let _ = app.handle().plugin(plugin);
                }
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            // Open the in-app Quit / Minimize confirmation modal when clicking window close
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                if let Some(wv) = window.app_handle().get_webview_window("main") {
                    let _ = wv.eval("window.__wtOpenQuitModal && window.__wtOpenQuitModal();");
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running Wraeclast Terminal");
}
