#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;

use anychat_core::RuntimePlan;
use anychat_runtime::Runtime;

fn main() {
    let workspace_root = std::env::var_os("ANYCHAT_WORKSPACE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("workspace"));
    let runtime = Runtime::new(RuntimePlan::desktop(workspace_root));

    tauri::Builder::default()
        .manage(runtime)
        .run(tauri::generate_context!())
        .expect("error while running AnyChat desktop application");
}
