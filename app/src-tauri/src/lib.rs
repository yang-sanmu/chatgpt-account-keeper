pub mod core_bridge;
pub mod instance;
pub mod paths;
pub mod settings;
pub mod tray;
pub mod update;

use std::sync::Arc;

use tauri::Manager;

/// 启动单进程桌面应用（P1 垂直切片：进程内 `Arc<KeeperCore>` + `tauri-specta`）。
///
/// 顺序约束：单实例守卫必须在任何窗口或数据库打开之前，且按规范化 `data_directory` 分域。
pub fn run() {
    let paths = match paths::AppPaths::resolve() {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("无法确定应用目录：{error}");
            std::process::exit(2);
        }
    };

    let Some(guard) = instance::try_acquire(&paths.data_directory) else {
        let activated = instance::signal_existing(&paths.data_directory);
        println!(
            "已有实例正在使用该数据目录（{}），已{}并退出本次启动。",
            paths.data_directory.display(),
            if activated {
                "将其窗口带到前台"
            } else {
                "尝试通知它"
            }
        );
        return;
    };

    let desktop_settings = settings::load(&paths.settings_file);
    let start_hidden = std::env::args().any(|argument| argument == "--hidden");
    let specta = core_bridge::specta_builder();

    #[cfg(debug_assertions)]
    {
        let target =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../src/ipc/coreBindings.ts");
        if let Err(error) = core_bridge::export_bindings_if_changed(&target) {
            eprintln!("导出 tauri-specta TypeScript 绑定失败：{error}");
        }
    }

    let mut builder = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init());

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        builder = builder
            .plugin(tauri_plugin_updater::Builder::new().build())
            .plugin(tauri_plugin_window_state::Builder::default().build())
            .plugin(tauri_plugin_autostart::init(
                tauri_plugin_autostart::MacosLauncher::LaunchAgent,
                Some(vec!["--hidden"]),
            ));
    }

    builder
        .invoke_handler(specta.invoke_handler())
        .setup(move |app| {
            let handle = app.handle().clone();
            let core_paths = paths.to_core_paths();
            let app_version = handle.package_info().version.to_string();

            let core_state = Arc::new(core_bridge::CoreState::with_resource_root(
                core_paths,
                handle.path().resource_dir().ok(),
                desktop_settings.clone(),
                app_version,
            ));

            let tray_handles = tray::build(&handle)?;
            core_state.set_tray_handles(Arc::clone(&tray_handles));
            app.manage(Arc::clone(&tray_handles));

            // 已有数据库时启动期立即按 fail-closed 规则校验 ipc.key 并打开核心；
            // 若坏钥/缺钥则停写并保留 startup_error 给前端恢复界面，绝不静默重建。
            if core_state.paths.data_directory_initialized() {
                if let Ok(core) = core_state.try_open_core() {
                    core_state.ensure_event_forwarder(&handle, &core);
                }
            }

            app.manage(Arc::clone(&core_state));

            // 同数据目录的第二实例激活信号。守卫所有权移入后台线程直至进程退出。
            {
                let handle = handle.clone();
                std::thread::spawn(move || loop {
                    if !guard.wait_for_activation() {
                        return;
                    }
                    let target = handle.clone();
                    let _ = handle.run_on_main_thread(move || {
                        tray::show_main_window(&target);
                    });
                });
            }

            if !start_hidden {
                if let Some(window) = handle.get_webview_window("main") {
                    let _ = window.show();
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // 关闭窗口绝不销毁 WebView，交由前端触发 hide_to_tray（只做 window.hide()）保住草稿。
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = tauri::Emitter::emit(window, "keeper://close-requested", ());
            }
        })
        .run(tauri::generate_context!())
        .expect("启动 Tauri 应用失败");
}
