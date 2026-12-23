#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::process::Command;
use tauri::{Manager, Emitter};
use tauri_plugin_shell::ShellExt;

#[tauri::command]
fn get_backend_url() -> String {
    std::env::var("NOVACLIP_API_URL").unwrap_or_else(|_| "http://127.0.0.1:8000".to_string())
}

#[tauri::command]
fn get_app_data_dir(app: tauri::AppHandle) -> Result<String, String> {
    app.path()
        .app_data_dir()
        .map(|p| p.to_string_lossy().to_string())
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn check_backend_health(url: String) -> Result<bool, String> {
    let client = reqwest::Client::new();
    let health = format!("{}/health", url.trim_end_matches('/'));
    match client.get(&health).timeout(std::time::Duration::from_secs(3)).send().await {
        Ok(r) => Ok(r.status().is_success()),
        Err(e) => Err(e.to_string()),
    }
}

/// Bundled files declared with "../" in tauri.conf.json are installed under "_up_".
fn backend_resources(resource_dir: &Path) -> PathBuf {
    resource_dir.join("_up_").join("backend")
}

fn venv_dir(app_data: &Path) -> PathBuf {
    app_data.join("novaclip_reframe").join("venv")
}

fn venv_python(venv: &Path) -> PathBuf {
    if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    }
}

/// Create the Python environment on first launch. Runs in the background and is
/// retried on the next launch until the dependencies have installed.
fn ensure_venv(app: &tauri::AppHandle) {
    let app_data = app.path().app_data_dir().unwrap_or_else(|_| std::env::temp_dir());
    let resource_dir = app.path().resource_dir().unwrap_or_else(|_| app_data.clone());
    std::thread::spawn(move || bootstrap_venv(&app_data, &resource_dir));
}

fn bootstrap_venv(app_data: &Path, resource_dir: &Path) {
    let venv = venv_dir(app_data);
    let ready_marker = venv.join(".deps_ok");
    if ready_marker.exists() {
        return;
    }
    let python = venv_python(&venv);
    if !python.exists() {
        let bundled = resource_dir.join("resources").join("python");
        let base = [
            bundled.join("python.exe"),
            bundled.join("bin").join("python3"),
        ]
        .into_iter()
        .find(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "python" } else { "python3" }));

        let _ = std::fs::create_dir_all(app_data.join("novaclip_reframe"));
        match Command::new(&base).arg("-m").arg("venv").arg(&venv).output() {
            Ok(o) if o.status.success() => tracing::info!("venv created"),
            Ok(o) => {
                tracing::warn!("venv create failed: {}", String::from_utf8_lossy(&o.stderr));
                return;
            }
            Err(e) => {
                tracing::warn!("No usable Python ({:?}): {}", base, e);
                return;
            }
        }
    }

    let reqs = [
        "yt-dlp", "edge-tts", "gtts",
        "ultralytics>=8.3.0", "mediapipe==0.10.14", "numpy>=1.26",
        "opencv-python>=4.10.0.84", "scenedetect>=0.6.4", "lap>=0.5.12",
        "torch>=2.2", "torchvision>=0.17",
    ];
    tracing::info!("Installing Python dependencies (first launch, takes a few minutes)...");
    let result = Command::new(&python)
        .args(["-m", "pip", "install", "--no-cache-dir"])
        .args(["--extra-index-url", "https://download.pytorch.org/whl/cpu"])
        .args(reqs)
        .output();
    match result {
        Ok(o) if o.status.success() => {
            let _ = std::fs::write(&ready_marker, "ok");
            tracing::info!("Python dependencies installed");
        }
        Ok(o) => tracing::warn!("pip install failed: {}", String::from_utf8_lossy(&o.stderr)),
        Err(e) => tracing::warn!("pip spawn failed: {}", e),
    }
}

fn spawn_backend(app: &tauri::AppHandle) {
    let app_data = app.path().app_data_dir().unwrap_or_else(|_| std::env::temp_dir());
    let resource_dir = app.path().resource_dir().unwrap_or_else(|_| app_data.clone());
    let db_path = app_data.join("novaclip.db");
    let output_dir = app_data.join("outputs");
    let temp_dir = app.path().app_cache_dir().unwrap_or_else(|_| app_data.join("temp"));

    let _ = std::fs::create_dir_all(&output_dir);
    let _ = std::fs::create_dir_all(&temp_dir);

    let resources = backend_resources(&resource_dir);
    let venv = venv_dir(&app_data);

    // The sidecar needs ffmpeg/ffprobe (next to the app), the venv tools and,
    // on Windows, libvosk.dll, without which it cannot start at all.
    let mut path_dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        path_dirs.push(dir);
    }
    path_dirs.push(venv.join(if cfg!(windows) { "Scripts" } else { "bin" }));
    if cfg!(windows) {
        path_dirs.push(resources.join("models").join("vosk-win64-0.3.45"));
    }
    path_dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
    let path = std::env::join_paths(path_dirs).unwrap_or_default();

    // DATABASE_URL needs sqlite:// prefix with absolute path
    let db_url = format!("sqlite://{}?mode=rwc", db_path.to_string_lossy().replace('\\', "/"));
    let port = std::env::var("NOVACLIP_PORT").unwrap_or_else(|_| "8000".to_string());

    tracing::info!("Spawning novaclip-api sidecar: db_url={}, output={:?}, temp={:?}, port={}", db_url, output_dir, temp_dir, port);

    let app_handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let sidecar = match app_handle.shell().sidecar("novaclip-api") {
            Ok(s) => s
                .current_dir(app_data.clone())
                .env("PATH", path)
                .env("DATABASE_URL", db_url)
                .env("OUTPUT_DIR", output_dir.to_string_lossy().to_string())
                .env("TEMP_DIR", temp_dir.to_string_lossy().to_string())
                .env("PORT", port)
                .env("NOVACLIP_VENV_DIR", venv)
                .env("NOVACLIP_REFRAME_DIR", resources.join("novaclip_reframe"))
                .env("NOVACLIP_SCRIPTS_DIR", &resources)
                .env("VOSK_MODEL_PATH", resources.join("models").join("vosk-model-small-en-us-0.15"))
                .env("CORS_ORIGINS", "http://localhost:5173,http://localhost:3000,tauri://localhost,https://tauri.localhost,http://tauri.localhost")
                .env("RUST_LOG", "novaclip_api=info,novaclip_worker=info"),
            Err(e) => {
                tracing::warn!("Sidecar binary not found (dev mode - run backend manually): {}", e);
                return;
            }
        };

        match sidecar.spawn() {
            Ok((mut rx, child)) => {
                tracing::info!("Sidecar spawned, pid: {:?}", child.pid());
                use tauri_plugin_shell::process::CommandEvent;
                while let Some(event) = rx.recv().await {
                    match event {
                        CommandEvent::Stdout(line) => tracing::info!("[backend] {}", String::from_utf8_lossy(&line)),
                        CommandEvent::Stderr(line) => tracing::warn!("[backend] {}", String::from_utf8_lossy(&line)),
                        CommandEvent::Terminated(payload) => {
                            tracing::warn!("Backend terminated: {:?}", payload);
                            app_handle.emit("backend-terminated", format!("{:?}", payload)).ok();
                            break;
                        }
                        _ => {}
                    }
                }
            }
            Err(e) => {
                tracing::error!("Failed to spawn sidecar: {}", e);
                app_handle.emit("backend-error", format!("spawn failed: {}", e)).ok();
            }
        }
    });
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_window_state::Builder::default().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_http::init())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![get_backend_url, get_app_data_dir, check_backend_health])
        .setup(|app| {
            // Logging
            #[cfg(debug_assertions)]
            {
                let _ = tracing_subscriber::fmt::try_init();
            }

            // Ensure app data dirs exist for backend: outputs, temp, data
            if let Ok(app_data) = app.path().app_data_dir() {
                let _ = std::fs::create_dir_all(app_data.join("outputs"));
                let _ = std::fs::create_dir_all(app_data.join("temp"));
                let _ = std::fs::create_dir_all(app_data.join("data"));
                tracing::info!("App data dir: {:?}", app_data);
            }
            if let Ok(app_cache) = app.path().app_cache_dir() {
                let _ = std::fs::create_dir_all(app_cache.join("temp"));
            }

            // Zero-dep venv bootstrap + bundled ffmpeg PATH, then spawn sidecar
            ensure_venv(&app.handle());
            spawn_backend(&app.handle());

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running NovaClip desktop");
}
