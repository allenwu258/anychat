#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{env, path::PathBuf};

use anychat_runtime::{default_workspace_root, ApiEntry, Runtime, RuntimePlan};
use tauri::{WebviewUrl, WebviewWindowBuilder};
use url::Url;

fn main() {
    if let Err(error) = start() {
        show_startup_error(&format!("AnyChat 无法启动。\n\n{error}"));
        std::process::exit(1);
    }
}

fn start() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(windows)]
    tauri::webview_version().map_err(|error| {
        format!("无法加载 Microsoft Edge WebView2 Runtime。请在当前 Windows 用户下安装 Evergreen x64 Runtime，然后重新打开 AnyChat。\n\nhttps://developer.microsoft.com/microsoft-edge/webview2/\n\n{error}")
    })?;
    let workspace = workspace_path()?;
    let runtime =
        tauri::async_runtime::block_on(Runtime::start_desktop(RuntimePlan::desktop(workspace)))?;
    let origin = runtime
        .desktop_origin()
        .ok_or("desktop runtime did not create its web listener")?;
    let ticket = runtime.issue_ticket(ApiEntry::Desktop, origin)?;
    let page_url = Runtime::ticket_url(origin, &ticket.token)?;
    let page_url = Url::parse(&page_url)?;

    let runtime_on_exit = runtime.clone();
    let result = tauri::Builder::default()
        .manage(runtime)
        .setup(move |app| {
            WebviewWindowBuilder::new(app, "main", WebviewUrl::External(page_url.clone()))
                .title("AnyChat")
                .inner_size(1280.0, 800.0)
                .min_inner_size(360.0, 480.0)
                .build()?;
            Ok(())
        })
        .build(tauri::generate_context!());

    let result = result.map(|app| app.run_return(|_, _| {}));
    tauri::async_runtime::block_on(runtime_on_exit.shutdown());
    let exit_code = result?;
    if exit_code != 0 {
        return Err(format!("桌面事件循环退出，状态码 {exit_code}").into());
    }
    Ok(())
}

fn workspace_path() -> Result<PathBuf, Box<dyn std::error::Error>> {
    if let Some(workspace) = env::var_os("ANYCHAT_WORKSPACE") {
        return Ok(PathBuf::from(workspace));
    }
    if let Some(data_dir) = env::var_os("ANYCHAT_DATA_DIR") {
        return Ok(PathBuf::from(data_dir).join("workspace"));
    }
    let mut arguments = env::args().skip(1);
    let mut workspace = None;
    let mut data_dir = None;
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--workspace" => {
                let path = arguments.next().ok_or("--workspace needs a value")?;
                workspace = Some(PathBuf::from(path));
            }
            "--data-dir" => {
                let path = arguments.next().ok_or("--data-dir needs a value")?;
                data_dir = Some(PathBuf::from(path));
            }
            _ => return Err(format!("unknown desktop option {argument:?}").into()),
        }
    }
    if let Some(workspace) = workspace {
        return Ok(workspace);
    }
    if let Some(data_dir) = data_dir {
        return Ok(data_dir.join("workspace"));
    }
    Ok(default_workspace_root()?)
}

fn show_startup_error(message: &str) {
    #[cfg(windows)]
    {
        use std::{ffi::OsStr, os::windows::ffi::OsStrExt};
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

        let message: Vec<u16> = OsStr::new(message).encode_wide().chain(Some(0)).collect();
        let title: Vec<u16> = OsStr::new("AnyChat").encode_wide().chain(Some(0)).collect();
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                message.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
    #[cfg(not(windows))]
    eprintln!("{message}");
}
