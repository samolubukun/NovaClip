//! Where the Python environment and helper scripts live. The desktop app sets the
//! environment variables; dev and Docker fall back to the working directory.

use std::path::PathBuf;

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn reframe_dir() -> PathBuf {
    env_path("NOVACLIP_REFRAME_DIR").unwrap_or_else(|| cwd().join("novaclip_reframe"))
}

pub fn venv_dir() -> PathBuf {
    env_path("NOVACLIP_VENV_DIR").unwrap_or_else(|| reframe_dir().join("venv"))
}

/// Path of an executable inside the venv (it may not exist).
pub fn venv_bin(name: &str) -> PathBuf {
    if cfg!(target_os = "windows") {
        venv_dir().join("Scripts").join(format!("{}.exe", name))
    } else {
        venv_dir().join("bin").join(name)
    }
}

/// The venv interpreter when present, otherwise the system one.
pub fn python() -> PathBuf {
    let venv = venv_bin("python");
    if venv.exists() {
        venv
    } else if cfg!(target_os = "windows") {
        PathBuf::from("python")
    } else {
        PathBuf::from("python3")
    }
}

pub fn script(name: &str) -> PathBuf {
    env_path("NOVACLIP_SCRIPTS_DIR").unwrap_or_else(cwd).join(name)
}
