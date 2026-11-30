mod network;
mod preferences;

use std::{
    env,
    io::{self, BufRead, Write},
    path::PathBuf,
    process::Command,
};

use anychat_runtime::{
    default_workspace_root, launcher_config_path, ApiEntry, Runtime, RuntimeError, RuntimePlan,
};
use network::{list_ipv4_adapters, parse_ipv4};
use preferences::{
    FrontendBindPreference, LauncherPreferences, NetworkAdapter, PortMode, PortPreference,
};
use tokio::sync::mpsc;

#[derive(Debug, Default)]
struct CliOptions {
    mode: Option<String>,
    data_dir: Option<PathBuf>,
    frontend_port: Option<PortPreference>,
    backend_port: Option<PortPreference>,
    frontend_bind: Option<FrontendBindPreference>,
    tls_cert_file: Option<PathBuf>,
    tls_key_file: Option<PathBuf>,
    help: bool,
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("AnyChat Launcher: {error}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let options = parse_args(env::args().skip(1))?;
    if options.help {
        print_usage();
        return Ok(());
    }

    let app_data = resolve_app_data_dir(options.data_dir.as_deref())?;
    let workspace = resolve_workspace(&app_data, options.data_dir.is_some())?;
    let config_path = app_data.join("launcher.ini");
    let (mut preferences, warning) = LauncherPreferences::load_or_default(&config_path);
    if let Some(warning) = warning.as_deref() {
        println!("[!] {warning}");
    }
    apply_overrides(&mut preferences, &options);
    if let FrontendBindPreference::Adapter { id, last_ipv4 } = &mut preferences.frontend_bind {
        if id.is_empty() {
            let adapters = list_ipv4_adapters()?;
            *id = adapters
                .iter()
                .find(|adapter| adapter.ipv4 == *last_ipv4)
                .map(|adapter| adapter.id.clone())
                .ok_or_else(|| format!("no network adapter currently owns {last_ipv4}"))?;
        }
    }

    match options.mode.as_deref() {
        Some("desktop") => launch_desktop(&app_data, &workspace),
        Some("service") => run_service(workspace, config_path, preferences, true).await,
        Some(mode) => Err(format!("unknown mode {mode:?}. Use desktop or service").into()),
        None => run_menu(app_data, workspace, config_path, preferences, true).await,
    }
}

fn parse_args(arguments: impl Iterator<Item = String>) -> Result<CliOptions, String> {
    let mut options = CliOptions::default();
    let mut arguments = arguments.peekable();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--help" | "-h" => options.help = true,
            "--mode" => options.mode = Some(next_value(&mut arguments, "--mode")?),
            "--data-dir" => {
                options.data_dir = Some(PathBuf::from(next_value(&mut arguments, "--data-dir")?))
            }
            "--frontend-port" => {
                options.frontend_port = Some(parse_port_preference(&next_value(
                    &mut arguments,
                    "--frontend-port",
                )?)?)
            }
            "--backend-port" => {
                options.backend_port = Some(parse_port_preference(&next_value(
                    &mut arguments,
                    "--backend-port",
                )?)?)
            }
            "--frontend-bind" => {
                let value = next_value(&mut arguments, "--frontend-bind")?;
                options.frontend_bind = Some(match value.as_str() {
                    "loopback" => FrontendBindPreference::Loopback,
                    "all_ipv4" => FrontendBindPreference::AllIpv4,
                    _ => {
                        let ipv4 = parse_ipv4(&value)?;
                        FrontendBindPreference::Adapter {
                            id: String::new(),
                            last_ipv4: ipv4,
                        }
                    }
                });
            }
            "--tls-cert" => {
                options.tls_cert_file =
                    Some(PathBuf::from(next_value(&mut arguments, "--tls-cert")?))
            }
            "--tls-key" => {
                options.tls_key_file = Some(PathBuf::from(next_value(&mut arguments, "--tls-key")?))
            }
            unknown => return Err(format!("unknown option {unknown:?}. Use --help for usage")),
        }
    }
    if options.tls_cert_file.is_some() != options.tls_key_file.is_some() {
        return Err("--tls-cert and --tls-key must be supplied together".into());
    }
    Ok(options)
}

fn next_value(
    arguments: &mut impl Iterator<Item = String>,
    option: &str,
) -> Result<String, String> {
    arguments
        .next()
        .ok_or_else(|| format!("{option} needs a value"))
}

fn parse_port_preference(value: &str) -> Result<PortPreference, String> {
    match value {
        "default" => Ok(PortPreference::default_port(0)),
        "auto" => Ok(PortPreference {
            mode: PortMode::Automatic,
            port: 0,
        }),
        _ => {
            let port = value
                .parse::<u16>()
                .map_err(|_| format!("{value:?} is not a valid port"))?;
            if port == 0 {
                return Err("port 0 is reserved for auto assignment. Use auto".into());
            }
            Ok(PortPreference {
                mode: PortMode::Fixed,
                port,
            })
        }
    }
}

fn apply_overrides(preferences: &mut LauncherPreferences, options: &CliOptions) {
    if let Some(port) = options.frontend_port {
        preferences.frontend_port = match port.mode {
            PortMode::Default => PortPreference::default_port(47_383),
            PortMode::Automatic => PortPreference {
                mode: PortMode::Automatic,
                port: preferences.frontend_port.port,
            },
            PortMode::Fixed => port,
        };
    }
    if let Some(port) = options.backend_port {
        preferences.backend_port = match port.mode {
            PortMode::Default => PortPreference::default_port(47_384),
            PortMode::Automatic => PortPreference {
                mode: PortMode::Automatic,
                port: preferences.backend_port.port,
            },
            PortMode::Fixed => port,
        };
    }
    if let Some(binding) = &options.frontend_bind {
        preferences.frontend_bind = binding.clone();
    }
    if let Some(certificate) = &options.tls_cert_file {
        preferences.tls_cert_file = Some(certificate.clone());
    }
    if let Some(key) = &options.tls_key_file {
        preferences.tls_key_file = Some(key.clone());
    }
}

fn resolve_app_data_dir(override_dir: Option<&std::path::Path>) -> Result<PathBuf, RuntimeError> {
    if let Some(path) = override_dir {
        return Ok(path.to_path_buf());
    }
    let configured_root = env::var_os("ANYCHAT_DATA_DIR").map(PathBuf::from);
    match configured_root {
        Some(path) => Ok(path),
        None => launcher_config_path().map(|path| {
            path.parent()
                .expect("launcher config path always has a parent")
                .to_path_buf()
        }),
    }
}

fn resolve_workspace(
    app_data: &std::path::Path,
    explicit_data_dir: bool,
) -> Result<PathBuf, RuntimeError> {
    if !explicit_data_dir {
        if let Some(path) = env::var_os("ANYCHAT_WORKSPACE") {
            return Ok(PathBuf::from(path));
        }
    }
    if env::var_os("ANYCHAT_DATA_DIR").is_some() || explicit_data_dir {
        return Ok(app_data.join("workspace"));
    }
    default_workspace_root()
}

async fn run_menu(
    app_data: PathBuf,
    workspace: PathBuf,
    config_path: PathBuf,
    mut preferences: LauncherPreferences,
    save_preferences_after_start: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        println!();
        println!("AnyChat Launcher");
        println!("  1. 启动桌面应用");
        println!("  2. 启动服务模式");
        println!("  3. 配置服务监听");
        println!("  q. 退出");
        print!("选择操作: ");
        io::stdout().flush()?;
        let mut choice = String::new();
        if io::stdin().read_line(&mut choice)? == 0 {
            return Ok(());
        }
        match choice.trim() {
            "1" => launch_desktop(&app_data, &workspace)?,
            "2" => {
                run_service(
                    workspace.clone(),
                    config_path.clone(),
                    preferences.clone(),
                    save_preferences_after_start,
                )
                .await?
            }
            "3" => {
                preferences = configure_preferences(preferences, &config_path)?;
                let start = prompt_value("用新设置启动服务并在监听成功后保存吗？(Y/n)")?;
                if start.is_empty()
                    || start.eq_ignore_ascii_case("y")
                    || start.eq_ignore_ascii_case("yes")
                {
                    run_service(
                        workspace.clone(),
                        config_path.clone(),
                        preferences.clone(),
                        true,
                    )
                    .await?;
                } else {
                    println!("设置尚未保存。下次启动服务并通过监听检查后再保存。");
                }
            }
            "q" | "Q" => return Ok(()),
            _ => println!("请输入 1、2、3 或 q。"),
        }
    }
}

fn configure_preferences(
    mut preferences: LauncherPreferences,
    config_path: &std::path::Path,
) -> Result<LauncherPreferences, Box<dyn std::error::Error>> {
    println!("服务端口模式");
    preferences.frontend_port = prompt_port("前端", preferences.frontend_port)?;
    preferences.backend_port = prompt_port("后端", preferences.backend_port)?;

    println!("前端绑定范围");
    println!("  1. 仅本机回环");
    println!("  2. 全部 IPv4 接口");
    println!("  3. 指定网卡地址");
    let choice = prompt_value("选择 1、2 或 3")?;
    preferences.frontend_bind = match choice.trim() {
        "1" => FrontendBindPreference::Loopback,
        "2" => FrontendBindPreference::AllIpv4,
        "3" => {
            let adapters = list_ipv4_adapters()?;
            if adapters.is_empty() {
                return Err("没有可用的非回环 IPv4 网卡".into());
            }
            print_adapters(&adapters);
            let index = prompt_value("输入网卡序号")?.trim().parse::<usize>()?;
            let adapter = adapters
                .get(index.checked_sub(1).ok_or("网卡序号从 1 开始")?)
                .ok_or("网卡序号超出范围")?;
            FrontendBindPreference::Adapter {
                id: adapter.id.clone(),
                last_ipv4: adapter.ipv4,
            }
        }
        _ => return Err("无效的绑定范围".into()),
    };

    if matches!(preferences.frontend_bind, FrontendBindPreference::Loopback) {
        preferences.tls_cert_file = None;
        preferences.tls_key_file = None;
    } else {
        preferences.tls_cert_file = Some(PathBuf::from(prompt_value("TLS 证书 PEM 路径")?));
        preferences.tls_key_file = Some(PathBuf::from(prompt_value("TLS 私钥 PEM 路径")?));
    }

    let _ = config_path;
    Ok(preferences)
}

fn prompt_port(
    label: &str,
    current: PortPreference,
) -> Result<PortPreference, Box<dyn std::error::Error>> {
    println!("{label}端口");
    println!("  1. 默认端口 ({})", current.port);
    println!("  2. 固定端口");
    println!("  3. 自动分配");
    let choice = prompt_value("选择 1、2 或 3")?;
    Ok(match choice.trim() {
        "1" => PortPreference {
            mode: PortMode::Default,
            port: current.port,
        },
        "2" => {
            let port = prompt_value("TCP 端口")?.trim().parse::<u16>()?;
            if port == 0 {
                return Err("固定端口必须大于 0".into());
            }
            PortPreference {
                mode: PortMode::Fixed,
                port,
            }
        }
        "3" => PortPreference {
            mode: PortMode::Automatic,
            port: current.port,
        },
        _ => return Err("无效的端口模式".into()),
    })
}

fn prompt_value(label: &str) -> io::Result<String> {
    print!("{label}: ");
    io::stdout().flush()?;
    let mut value = String::new();
    io::stdin().read_line(&mut value)?;
    Ok(value.trim().to_owned())
}

fn launch_desktop(
    app_data: &std::path::Path,
    workspace: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let current = env::current_exe()?;
    let directory = current
        .parent()
        .ok_or("Launcher executable has no parent directory")?;
    let executable = ["anychat", "anychat-desktop"]
        .map(|name| directory.join(format!("{name}{}", env::consts::EXE_SUFFIX)))
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| {
            format!(
                "同目录下找不到桌面程序 anychat{}（{}）",
                env::consts::EXE_SUFFIX,
                directory.display()
            )
        })?;
    Command::new(executable)
        .arg("--workspace")
        .arg(workspace)
        .arg("--data-dir")
        .arg(app_data)
        .env_remove("ANYCHAT_WORKSPACE")
        .env_remove("ANYCHAT_DATA_DIR")
        .spawn()?;
    Ok(())
}

async fn run_service(
    workspace: PathBuf,
    config_path: PathBuf,
    preferences: LauncherPreferences,
    save_preferences_after_start: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let adapters = list_ipv4_adapters()?;
    let service_config = preferences
        .runtime_config(&adapters)
        .map_err(io::Error::other)?;
    let runtime = Runtime::start_service(RuntimePlan::service(workspace), service_config).await?;

    if save_preferences_after_start {
        if let Err(error) = preferences.save_atomic(&config_path) {
            eprintln!("[!] 服务已启动，但 Launcher 偏好保存失败: {error}");
        }
    }

    println!(
        "服务模式已启动。工作区由当前进程独占: {}",
        runtime.workspace_root().display()
    );
    println!(
        "本机管理入口: {}",
        runtime.backend_origin().unwrap_or_default()
    );
    println!("后端只监听 127.0.0.1。前端入口:");
    for (index, origin) in runtime.frontend_origins().iter().enumerate() {
        println!("  {}. {origin}", index + 1);
    }
    println!("命令: status | open | pair local | pair <前端序号> | revoke | quit");

    let (line_sender, mut lines) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            match line {
                Ok(line) => {
                    if line_sender.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    loop {
        tokio::select! {
            signal = tokio::signal::ctrl_c() => {
                if let Err(error) = signal {
                    eprintln!("无法监听 Ctrl+C: {error}");
                }
                println!("正在安全停止服务…");
                break;
            }
            line = lines.recv() => {
                let Some(line) = line else { break; };
                if handle_console_command(&runtime, &line)? {
                    break;
                }
            }
        }
    }
    runtime.shutdown().await;
    println!("服务已停止。工作区锁已释放。");
    Ok(())
}

fn handle_console_command(runtime: &Runtime, line: &str) -> io::Result<bool> {
    let mut words = line.split_whitespace();
    match words
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "status" => {
            println!("运行模式: service");
            println!("工作区: {}", runtime.workspace_root().display());
            println!("工作区锁: {}", runtime.lock_path().display());
            println!("后端: {}", runtime.backend_origin().unwrap_or_default());
            for (index, origin) in runtime.frontend_origins().iter().enumerate() {
                println!("前端 {}: {origin}", index + 1);
            }
        }
        "open" | "pair" => {
            let target = words.next().unwrap_or_default();
            let (entry, origin) =
                if target == "local" || target.is_empty() && line.starts_with("open") {
                    (
                        ApiEntry::Backend,
                        runtime.backend_origin().unwrap_or_default(),
                    )
                } else if let Ok(index) = target.parse::<usize>() {
                    let Some(origin) = index
                        .checked_sub(1)
                        .and_then(|index| runtime.frontend_origins().get(index))
                    else {
                        println!(
                            "前端序号不存在。可用序号为 1 到 {}。",
                            runtime.frontend_origins().len()
                        );
                        return Ok(false);
                    };
                    (ApiEntry::Frontend, origin.as_str())
                } else if target.is_empty() {
                    println!("本机管理用 `pair local`。局域网配对请指定前端序号:");
                    for (index, origin) in runtime.frontend_origins().iter().enumerate() {
                        println!("  {}. {origin}", index + 1);
                    }
                    return Ok(false);
                } else {
                    println!("使用 pair local 或 pair <前端序号>。");
                    return Ok(false);
                };
            let ticket = runtime
                .issue_ticket(entry, origin)
                .map_err(io::Error::other)?;
            let url = Runtime::ticket_url(origin, &ticket.token).map_err(io::Error::other)?;
            println!("配对链接有效期约 60 秒，仅可兑换一次:");
            println!("{url}");
            if line.starts_with("open") {
                open_browser(&url)?;
            }
        }
        "revoke" => {
            let count = runtime.revoke_lan_sessions();
            println!("已撤销 {count} 个局域网会话，并取消这些会话的活动观察流。");
        }
        "quit" | "exit" => return Ok(true),
        "" => {}
        _ => {
            println!("未知命令。可用命令: status | open | pair local | pair <序号> | revoke | quit")
        }
    }
    Ok(false)
}

fn open_browser(url: &str) -> io::Result<()> {
    #[cfg(windows)]
    {
        Command::new("cmd").args(["/C", "start", "", url]).spawn()?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(url).spawn()?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open").arg(url).spawn()?;
        Ok(())
    }
}

fn print_adapters(adapters: &[NetworkAdapter]) {
    for (index, adapter) in adapters.iter().enumerate() {
        println!("  {}. {} — {}", index + 1, adapter.id, adapter.ipv4);
    }
}

fn print_usage() {
    println!(
        "AnyChat Launcher\n\n\
Usage:\n\
  anychat-launcher                         Open the interactive menu\n\
  anychat-launcher --mode desktop          Launch the sibling desktop app\n\
  anychat-launcher --mode service [options]\n\n\
Options:\n\
  --data-dir <path>          AnyChat data root. Workspace and launcher.ini are stored below it\n\
  --frontend-port <default|auto|port>\n\
  --backend-port <default|auto|port>\n\
  --frontend-bind <loopback|all_ipv4|ipv4>\n\
  --tls-cert <pem-path>      Required with a non-loopback frontend bind\n\
  --tls-key <pem-path>       Required with a non-loopback frontend bind\n\
  -h, --help                 Show this help"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_explicit_service_options() {
        let options = parse_args(
            [
                "--mode",
                "service",
                "--backend-port",
                "auto",
                "--frontend-port",
                "47399",
                "--frontend-bind",
                "all_ipv4",
                "--tls-cert",
                "cert.pem",
                "--tls-key",
                "key.pem",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap();
        assert_eq!(options.mode.as_deref(), Some("service"));
        assert_eq!(options.backend_port.unwrap().mode, PortMode::Automatic);
        assert_eq!(options.frontend_port.unwrap().port, 47_399);
        assert_eq!(options.frontend_bind, Some(FrontendBindPreference::AllIpv4));
    }

    #[test]
    fn launcher_menu_default_and_service_options_are_distinct() {
        let options =
            parse_args(["--data-dir", "C:\\AnyChat"].into_iter().map(str::to_owned)).unwrap();
        assert!(options.mode.is_none());
        assert_eq!(options.data_dir, Some(PathBuf::from("C:\\AnyChat")));
        assert!(parse_args(["--tls-cert", "cert.pem"].into_iter().map(str::to_owned)).is_err());
    }

    #[test]
    fn automatic_ports_keep_the_default_for_the_next_configuration_prefill() {
        let mut preferences = LauncherPreferences::default();
        let options = parse_args(
            ["--frontend-port", "auto", "--backend-port", "auto"]
                .into_iter()
                .map(str::to_owned),
        )
        .unwrap();
        apply_overrides(&mut preferences, &options);

        assert_eq!(preferences.frontend_port.port, 47_383);
        assert_eq!(preferences.backend_port.port, 47_384);
    }
}
