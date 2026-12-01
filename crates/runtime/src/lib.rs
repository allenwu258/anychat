mod assets;
mod workspace_lock;

use std::{
    fs, io,
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener as StdTcpListener},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use anychat_infra::Infrastructure;
use anychat_local_api::{AccessScope, ApiContext, AuthService, IssuedTicket};
use axum::{serve, Router};
use axum_server::{tls_rustls::RustlsConfig, Handle as TlsHandle};
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::workspace_lock::WorkspaceLock;

pub use anychat_core::{RuntimeMode, RuntimePlan};
pub use anychat_infra::WorkspaceInfo;
pub use anychat_local_api::ApiEntry;

const DEFAULT_FRONTEND_PORT: u16 = 47_383;
const DEFAULT_BACKEND_PORT: u16 = 47_384;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum PortSelection {
    Default,
    Fixed(u16),
    Automatic,
}

impl PortSelection {
    fn selected_port(self, default: u16) -> u16 {
        match self {
            Self::Default => default,
            Self::Fixed(port) => port,
            Self::Automatic => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum FrontendBinding {
    Loopback,
    AllIpv4,
    Address(Ipv4Addr),
}

impl FrontendBinding {
    fn address(self) -> Ipv4Addr {
        match self {
            Self::Loopback => Ipv4Addr::LOCALHOST,
            Self::AllIpv4 => Ipv4Addr::UNSPECIFIED,
            Self::Address(address) => address,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TlsFiles {
    pub certificate: PathBuf,
    pub private_key: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ServiceListenerConfig {
    pub frontend_port: PortSelection,
    pub backend_port: PortSelection,
    pub frontend_binding: FrontendBinding,
    pub tls: Option<TlsFiles>,
}

impl Default for ServiceListenerConfig {
    fn default() -> Self {
        Self {
            frontend_port: PortSelection::Default,
            backend_port: PortSelection::Default,
            frontend_binding: FrontendBinding::Loopback,
            tls: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("cannot resolve the current user's local data directory")]
    LocalDataDirectoryUnavailable,
    #[error("workspace startup failed: {0}")]
    Workspace(#[from] io::Error),
    #[error("workspace is already in use: {0}")]
    WorkspaceBusy(PathBuf),
    #[error("runtime configuration is invalid: {0}")]
    InvalidConfiguration(String),
    #[error("listener startup failed for {address}: {source}")]
    Listener {
        address: SocketAddr,
        #[source]
        source: io::Error,
    },
    #[error("TLS configuration failed: {0}")]
    Tls(String),
    #[error("workspace storage failed: {0}")]
    Infrastructure(#[from] anychat_infra::InfrastructureError),
}

#[derive(Debug)]
struct RunningServer {
    task: JoinHandle<()>,
    tls_handle: Option<TlsHandle>,
}

#[derive(Debug)]
struct RuntimeInner {
    mode: RuntimeMode,
    infrastructure: Infrastructure,
    workspace_lock: std::sync::Mutex<Option<WorkspaceLock>>,
    lock_path: PathBuf,
    auth: AuthService,
    desktop_origin: Option<String>,
    backend_origin: Option<String>,
    frontend_origins: Vec<String>,
    shutdown: CancellationToken,
    servers: tokio::sync::Mutex<Vec<RunningServer>>,
    shutdown_started: AtomicBool,
}

impl Drop for RuntimeInner {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

#[derive(Debug, Clone)]
pub struct Runtime(Arc<RuntimeInner>);

impl Runtime {
    pub async fn start(plan: RuntimePlan) -> Result<Self, RuntimeError> {
        match plan.mode {
            RuntimeMode::Desktop => Self::start_desktop(plan).await,
            RuntimeMode::Service => {
                Self::start_service(plan, ServiceListenerConfig::default()).await
            }
        }
    }

    pub async fn start_desktop(plan: RuntimePlan) -> Result<Self, RuntimeError> {
        if plan.mode != RuntimeMode::Desktop {
            return Err(RuntimeError::InvalidConfiguration(
                "desktop startup requires a desktop runtime plan".into(),
            ));
        }

        let workspace_lock = acquire_workspace_lock(&plan)?;
        let infrastructure = Infrastructure::open(workspace_lock.root()).await?;
        let workspace_id = infrastructure.workspace_info().id;
        let lock_path = workspace_lock.lock_path().to_path_buf();
        let epoch = infrastructure.workspace_info().epoch;
        let auth = AuthService::new_with_data_version(
            workspace_id,
            epoch,
            infrastructure.workspace_info().data_version as u64,
        );

        let listener = bind_listener(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))?;
        let address = listener.local_addr().map_err(RuntimeError::Workspace)?;
        let origin = origin_for_address(address, "http");
        let api_context = ApiContext::new(
            auth.clone(),
            ApiEntry::Desktop,
            RuntimeMode::Desktop.as_str(),
            [origin.clone()],
        )
        .with_run_service(Arc::new(infrastructure.clone()))
        .with_workspace_service(Arc::new(infrastructure.clone()))
        .with_search_service(Arc::new(infrastructure.clone()))
        .with_backup_service(Arc::new(infrastructure.clone()))
        .with_provider_service(Arc::new(infrastructure.clone()));
        let router = app_router(api_context.clone());
        let shutdown = CancellationToken::new();
        let server = spawn_plain_listener(listener, router, shutdown.clone())?;

        Ok(Self(Arc::new(RuntimeInner {
            mode: RuntimeMode::Desktop,
            infrastructure,
            workspace_lock: std::sync::Mutex::new(Some(workspace_lock)),
            lock_path,
            auth,
            desktop_origin: Some(origin),
            backend_origin: None,
            frontend_origins: Vec::new(),
            shutdown,
            servers: tokio::sync::Mutex::new(vec![server]),
            shutdown_started: AtomicBool::new(false),
        })))
    }

    pub async fn start_service(
        plan: RuntimePlan,
        config: ServiceListenerConfig,
    ) -> Result<Self, RuntimeError> {
        if plan.mode != RuntimeMode::Service {
            return Err(RuntimeError::InvalidConfiguration(
                "service startup requires a service runtime plan".into(),
            ));
        }

        let frontend_ip = config.frontend_binding.address();
        if !frontend_ip.is_loopback() && config.tls.is_none() {
            return Err(RuntimeError::InvalidConfiguration(
                "a TLS certificate and private key are required when the frontend binds outside loopback".into(),
            ));
        }
        if frontend_ip.is_loopback() && config.tls.is_some() {
            return Err(RuntimeError::InvalidConfiguration(
                "TLS is configured for a loopback-only frontend. Remove the TLS paths or bind a network interface".into(),
            ));
        }

        let workspace_lock = acquire_workspace_lock(&plan)?;
        let lock_path = workspace_lock.lock_path().to_path_buf();
        let backend_port = config.backend_port.selected_port(DEFAULT_BACKEND_PORT);
        let backend_listener = bind_listener(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            backend_port,
        ))?;
        let backend_address = backend_listener
            .local_addr()
            .map_err(RuntimeError::Workspace)?;
        let backend_origin = origin_for_address(backend_address, "http");
        let frontend_port = config.frontend_port.selected_port(DEFAULT_FRONTEND_PORT);
        let frontend_listener =
            bind_listener(SocketAddr::new(IpAddr::V4(frontend_ip), frontend_port))?;
        let frontend_address = frontend_listener
            .local_addr()
            .map_err(RuntimeError::Workspace)?;
        let frontend_scheme = if config.tls.is_some() {
            "https"
        } else {
            "http"
        };
        let frontend_origins = frontend_origins(frontend_address, frontend_scheme)?;
        let secure_transport = config.tls.is_some();

        let tls_config = match config.tls {
            Some(files) => Some(
                load_tls_config(&files)
                    .await
                    .map_err(|error| RuntimeError::Tls(error.to_string()))?,
            ),
            None => None,
        };

        let infrastructure = Infrastructure::open(workspace_lock.root()).await?;
        let workspace_info = infrastructure.workspace_info();
        let auth = AuthService::new_with_data_version(
            workspace_info.id,
            workspace_info.epoch,
            workspace_info.data_version as u64,
        );
        let stream_limit = Arc::new(tokio::sync::Semaphore::new(8));
        let backend_context = ApiContext::new(
            auth.clone(),
            ApiEntry::Backend,
            RuntimeMode::Service.as_str(),
            [backend_origin.clone()],
        )
        .with_run_service(Arc::new(infrastructure.clone()))
        .with_workspace_service(Arc::new(infrastructure.clone()))
        .with_search_service(Arc::new(infrastructure.clone()))
        .with_backup_service(Arc::new(infrastructure.clone()))
        .with_provider_service(Arc::new(infrastructure.clone()))
        .with_stream_limit(stream_limit.clone());
        let frontend_context = ApiContext::new(
            auth.clone(),
            ApiEntry::Frontend,
            RuntimeMode::Service.as_str(),
            frontend_origins.clone(),
        )
        .with_run_service(Arc::new(infrastructure.clone()))
        .with_workspace_service(Arc::new(infrastructure.clone()))
        .with_search_service(Arc::new(infrastructure.clone()))
        .with_backup_service(Arc::new(infrastructure.clone()))
        .with_provider_service(Arc::new(infrastructure.clone()))
        .with_stream_limit(stream_limit)
        .with_secure_transport(secure_transport);

        let shutdown = CancellationToken::new();
        let backend_task = spawn_plain_listener(
            backend_listener,
            app_router(backend_context),
            shutdown.clone(),
        )?;
        let frontend_server = match tls_config {
            Some(tls_config) => {
                spawn_tls_listener(frontend_listener, app_router(frontend_context), tls_config)
            }
            None => spawn_plain_listener(
                frontend_listener,
                app_router(frontend_context),
                shutdown.clone(),
            )?,
        };

        Ok(Self(Arc::new(RuntimeInner {
            mode: RuntimeMode::Service,
            infrastructure,
            workspace_lock: std::sync::Mutex::new(Some(workspace_lock)),
            lock_path,
            auth,
            desktop_origin: None,
            backend_origin: Some(backend_origin),
            frontend_origins,
            shutdown,
            servers: tokio::sync::Mutex::new(vec![backend_task, frontend_server]),
            shutdown_started: AtomicBool::new(false),
        })))
    }

    pub fn mode(&self) -> RuntimeMode {
        self.0.mode
    }

    pub fn workspace_root(&self) -> &Path {
        self.0.infrastructure.workspace_root()
    }

    pub fn workspace_info(&self) -> WorkspaceInfo {
        self.0.infrastructure.workspace_info()
    }

    pub fn lock_path(&self) -> &Path {
        &self.0.lock_path
    }

    pub fn desktop_origin(&self) -> Option<&str> {
        self.0.desktop_origin.as_deref()
    }

    pub fn backend_origin(&self) -> Option<&str> {
        self.0.backend_origin.as_deref()
    }

    pub fn frontend_origins(&self) -> &[String] {
        &self.0.frontend_origins
    }

    pub fn issue_ticket(
        &self,
        entry: ApiEntry,
        origin: &str,
    ) -> Result<IssuedTicket, RuntimeError> {
        let scope = match entry {
            ApiEntry::Desktop if self.mode() == RuntimeMode::Desktop => {
                let Some(expected) = self.desktop_origin() else {
                    return Err(RuntimeError::InvalidConfiguration(
                        "desktop listener is unavailable".into(),
                    ));
                };
                if expected != origin {
                    return Err(RuntimeError::InvalidConfiguration(
                        "ticket origin is not a desktop listener origin".into(),
                    ));
                }
                AccessScope::LocalAdmin
            }
            ApiEntry::Backend if self.mode() == RuntimeMode::Service => {
                if self.backend_origin() != Some(origin) {
                    return Err(RuntimeError::InvalidConfiguration(
                        "ticket origin is not the backend loopback origin".into(),
                    ));
                }
                AccessScope::LocalAdmin
            }
            ApiEntry::Frontend if self.mode() == RuntimeMode::Service => {
                let contexts = self
                    .0
                    .frontend_origins
                    .iter()
                    .any(|allowed| allowed == origin);
                if !contexts {
                    return Err(RuntimeError::InvalidConfiguration(
                        "ticket origin is not a configured frontend origin".into(),
                    ));
                }
                let parsed = Url::parse(origin)
                    .map_err(|error| RuntimeError::InvalidConfiguration(error.to_string()))?;
                let host = parsed.host().ok_or_else(|| {
                    RuntimeError::InvalidConfiguration("frontend origin has no host".into())
                })?;
                if host_is_loopback(host) {
                    AccessScope::LocalAdmin
                } else {
                    AccessScope::LanChat
                }
            }
            _ => {
                return Err(RuntimeError::InvalidConfiguration(
                    "the requested entry is not available in this runtime mode".into(),
                ));
            }
        };

        self.0
            .auth
            .issue_ticket(entry, origin.to_owned(), scope)
            .map_err(|error| RuntimeError::InvalidConfiguration(error.to_string()))
    }

    pub fn ticket_url(origin: &str, ticket: &str) -> Result<String, RuntimeError> {
        let mut url = Url::parse(origin)
            .map_err(|error| RuntimeError::InvalidConfiguration(error.to_string()))?;
        url.set_fragment(Some(&format!("ticket={ticket}")));
        Ok(url.to_string())
    }

    pub fn revoke_lan_sessions(&self) -> usize {
        self.0.auth.revoke_lan_sessions()
    }

    pub fn revoke_all_sessions(&self) -> usize {
        self.0.auth.revoke_all()
    }

    pub async fn shutdown(&self) {
        if self.0.shutdown_started.swap(true, Ordering::AcqRel) {
            return;
        }
        self.0.shutdown.cancel();
        self.0.auth.revoke_all();
        let mut servers = self.0.servers.lock().await;
        for server in servers.iter() {
            if let Some(handle) = &server.tls_handle {
                handle.graceful_shutdown(Some(Duration::from_secs(5)));
            }
        }
        for mut server in servers.drain(..) {
            if tokio::time::timeout(Duration::from_secs(6), &mut server.task)
                .await
                .is_err()
            {
                if let Some(handle) = server.tls_handle {
                    handle.shutdown();
                }
                server.task.abort();
                let _ = server.task.await;
            }
        }
        self.0.infrastructure.shutdown_runs().await;
        self.0.infrastructure.close().await;
        if let Ok(mut lock) = self.0.workspace_lock.lock() {
            lock.take();
        }
    }
}

pub fn default_workspace_root() -> Result<PathBuf, RuntimeError> {
    let data_dir = dirs::data_local_dir().ok_or(RuntimeError::LocalDataDirectoryUnavailable)?;
    Ok(data_dir.join("AnyChat").join("workspace"))
}

pub fn launcher_config_path() -> Result<PathBuf, RuntimeError> {
    let data_dir = dirs::data_local_dir().ok_or(RuntimeError::LocalDataDirectoryUnavailable)?;
    Ok(data_dir.join("AnyChat").join("launcher.ini"))
}

fn acquire_workspace_lock(plan: &RuntimePlan) -> Result<WorkspaceLock, RuntimeError> {
    match WorkspaceLock::acquire(plan.workspace_path()) {
        Ok(lock) => Ok(lock),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let path = fs::canonicalize(plan.workspace_path())
                .unwrap_or_else(|_| plan.workspace_path().to_path_buf());
            Err(RuntimeError::WorkspaceBusy(path))
        }
        Err(error) => Err(RuntimeError::Workspace(error)),
    }
}

fn bind_listener(address: SocketAddr) -> Result<StdTcpListener, RuntimeError> {
    let listener = StdTcpListener::bind(address)
        .map_err(|source| RuntimeError::Listener { address, source })?;
    listener
        .set_nonblocking(true)
        .map_err(RuntimeError::Workspace)?;
    Ok(listener)
}

fn app_router(context: ApiContext) -> Router {
    let routes = anychat_local_api::routes(context.clone());
    let router = Router::new().merge(routes).fallback(assets::serve);
    anychat_local_api::apply_request_guard(router, context)
}

fn spawn_plain_listener(
    listener: StdTcpListener,
    router: Router,
    shutdown: CancellationToken,
) -> Result<RunningServer, RuntimeError> {
    let listener = TcpListener::from_std(listener).map_err(RuntimeError::Workspace)?;
    let task = tokio::spawn(async move {
        if let Err(error) = serve(listener, router)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
        {
            eprintln!("AnyChat listener stopped: {error}");
        }
    });
    Ok(RunningServer {
        task,
        tls_handle: None,
    })
}

async fn load_tls_config(files: &TlsFiles) -> io::Result<RustlsConfig> {
    use rustls::pki_types::PrivateKeyDer;
    use rustls_pemfile::Item;

    let (certificate_pem, key_pem) = tokio::try_join!(
        tokio::fs::read(&files.certificate),
        tokio::fs::read(&files.private_key)
    )?;
    let certificates =
        rustls_pemfile::certs(&mut certificate_pem.as_slice()).collect::<Result<Vec<_>, _>>()?;
    let mut key = None;
    for item in rustls_pemfile::read_all(&mut key_pem.as_slice()) {
        let private_key = match item? {
            Item::Pkcs1Key(value) => PrivateKeyDer::Pkcs1(value),
            Item::Pkcs8Key(value) => PrivateKeyDer::Pkcs8(value),
            Item::Sec1Key(value) => PrivateKeyDer::Sec1(value),
            _ => continue,
        };
        if key.replace(private_key).is_some() {
            return Err(io::Error::other("expected exactly one TLS private key"));
        }
    }
    let key = key.ok_or_else(|| io::Error::other("TLS private key missing"))?;

    // The workspace enables both AWS-LC and ring through different dependencies.
    let mut config = rustls::ServerConfig::builder_with_provider(
        rustls::crypto::aws_lc_rs::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .map_err(io::Error::other)?
    .with_no_client_auth()
    .with_single_cert(certificates, key)
    .map_err(io::Error::other)?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(RustlsConfig::from_config(Arc::new(config)))
}

fn spawn_tls_listener(
    listener: StdTcpListener,
    router: Router,
    tls_config: RustlsConfig,
) -> RunningServer {
    let handle = TlsHandle::new();
    let task_handle = handle.clone();
    let task = tokio::spawn(async move {
        let server = axum_server::from_tcp_rustls(listener, tls_config)
            .handle(task_handle)
            .serve(router.into_make_service());
        if let Err(error) = server.await {
            eprintln!("AnyChat TLS frontend stopped: {error}");
        }
    });
    RunningServer {
        task,
        tls_handle: Some(handle),
    }
}

fn frontend_origins(address: SocketAddr, scheme: &str) -> Result<Vec<String>, RuntimeError> {
    let candidates: Vec<Ipv4Addr> = match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            let mut addresses = if_addrs::get_if_addrs()
                .map_err(|error| RuntimeError::InvalidConfiguration(error.to_string()))?
                .into_iter()
                .filter_map(|interface| match interface.addr {
                    if_addrs::IfAddr::V4(address) => Some(address.ip),
                    if_addrs::IfAddr::V6(_) => None,
                })
                .collect::<Vec<_>>();
            addresses.push(Ipv4Addr::LOCALHOST);
            addresses.sort_unstable();
            addresses.dedup();
            addresses
        }
        IpAddr::V4(ip) => vec![ip],
        IpAddr::V6(_) => {
            return Err(RuntimeError::InvalidConfiguration(
                "service frontends currently bind IPv4 addresses only".into(),
            ));
        }
    };

    let origins = candidates
        .into_iter()
        .map(|ip| origin_for_address(SocketAddr::new(IpAddr::V4(ip), address.port()), scheme))
        .collect::<Vec<_>>();
    if origins.is_empty() {
        return Err(RuntimeError::InvalidConfiguration(
            "the frontend listener has no address that can be used by a browser".into(),
        ));
    }
    Ok(origins)
}

fn origin_for_address(address: SocketAddr, scheme: &str) -> String {
    Url::parse(&format!("{scheme}://{address}"))
        .expect("socket addresses form valid URL authorities")
        .origin()
        .ascii_serialization()
}

fn host_is_loopback(host: url::Host<&str>) -> bool {
    match host {
        url::Host::Ipv4(address) => address.is_loopback(),
        url::Host::Ipv6(address) => address.is_loopback(),
        url::Host::Domain(host) => host.eq_ignore_ascii_case("localhost"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anychat_core::RuntimePlan;

    #[tokio::test]
    async fn desktop_runtime_uses_an_ephemeral_loopback_listener_and_holds_the_lock() {
        let temporary = tempfile::tempdir().unwrap();
        let runtime =
            Runtime::start_desktop(RuntimePlan::desktop(temporary.path().join("workspace")))
                .await
                .unwrap();
        let origin = runtime.desktop_origin().unwrap();
        assert!(origin.starts_with("http://127.0.0.1:"));
        let workspace_info = runtime.workspace_info().clone();

        assert!(http_status(origin).await.starts_with("HTTP/1.1 200"));
        assert!(matches!(
            Runtime::start_desktop(RuntimePlan::desktop(temporary.path().join("workspace"))).await,
            Err(RuntimeError::WorkspaceBusy(_))
        ));

        runtime.shutdown().await;
        let reopened =
            Runtime::start_desktop(RuntimePlan::desktop(temporary.path().join("workspace")))
                .await
                .unwrap();
        assert_eq!(reopened.workspace_info(), workspace_info);
        reopened.shutdown().await;
    }

    #[tokio::test]
    async fn failed_storage_startup_releases_the_workspace_lock() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = temporary.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("anychat.sqlite3"), b"invalid sqlite file").unwrap();

        let result = Runtime::start_desktop(RuntimePlan::desktop(&workspace)).await;
        assert!(matches!(result, Err(RuntimeError::Infrastructure(_))));
        assert!(WorkspaceLock::acquire(&workspace).is_ok());
    }

    #[tokio::test]
    async fn service_port_conflict_is_reported_before_opening_the_database() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = temporary.path().join("workspace");
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = occupied.local_addr().unwrap().port();
        let config = ServiceListenerConfig {
            backend_port: PortSelection::Fixed(port),
            frontend_port: PortSelection::Automatic,
            ..ServiceListenerConfig::default()
        };

        let result = Runtime::start_service(RuntimePlan::service(&workspace), config).await;
        assert!(matches!(result, Err(RuntimeError::Listener { .. })));
        assert!(!workspace.join("anychat.sqlite3").exists());
        assert!(WorkspaceLock::acquire(&workspace).is_ok());
        drop(occupied);
    }

    #[tokio::test]
    async fn desktop_bootstrap_rejects_foreign_origin_and_returns_a_bound_session() {
        let temporary = tempfile::tempdir().unwrap();
        let runtime =
            Runtime::start_desktop(RuntimePlan::desktop(temporary.path().join("workspace")))
                .await
                .unwrap();
        let origin = runtime.desktop_origin().unwrap();
        let workspace_info = runtime.workspace_info().clone();
        let ticket = runtime.issue_ticket(ApiEntry::Desktop, origin).unwrap();
        let body = serde_json::json!({ "ticket": ticket.token }).to_string();
        let foreign = raw_http(
            origin,
            "POST",
            "/api/v1/bootstrap",
            &[
                ("Origin", "http://localhost:47383"),
                ("Content-Type", "application/json"),
            ],
            &body,
        )
        .await;
        assert!(foreign.starts_with("HTTP/1.1 403"));

        let exchanged = raw_http(
            origin,
            "POST",
            "/api/v1/bootstrap",
            &[("Origin", origin), ("Content-Type", "application/json")],
            &body,
        )
        .await;
        assert!(exchanged.starts_with("HTTP/1.1 200"));
        let response_body = exchanged.split_once("\r\n\r\n").unwrap().1;
        let response: serde_json::Value = serde_json::from_str(response_body).unwrap();
        let session_token = response["sessionToken"].as_str().unwrap();
        let epoch = response["epoch"].as_str().unwrap();
        let unauthenticated = raw_http(
            origin,
            "GET",
            "/api/v1/not-mounted",
            &[("Origin", origin)],
            "",
        )
        .await;
        assert!(unauthenticated.starts_with("HTTP/1.1 401"));

        let missing_epoch = raw_http(
            origin,
            "POST",
            "/api/v1/not-mounted",
            &[
                ("Origin", origin),
                ("Authorization", &format!("Bearer {session_token}")),
                ("Content-Type", "application/json"),
            ],
            "{}",
        )
        .await;
        assert!(missing_epoch.starts_with("HTTP/1.1 409"));

        let meta = raw_http(
            origin,
            "GET",
            "/api/v1/meta",
            &[
                ("Origin", origin),
                ("Authorization", &format!("Bearer {session_token}")),
            ],
            "",
        )
        .await;
        assert!(meta.starts_with("HTTP/1.1 200"));
        assert!(meta.contains("\"accessScope\":\"local_admin\""));
        assert!(meta.contains(&format!("\"workspaceId\":\"{}\"", workspace_info.id)));
        assert!(meta.contains(&format!("\"epoch\":\"{}\"", workspace_info.epoch)));
        assert!(meta.contains("\"dataVersion\":1"));

        let authorized_missing_route = raw_http(
            origin,
            "POST",
            "/api/v1/not-mounted",
            &[
                ("Origin", origin),
                ("Authorization", &format!("Bearer {session_token}")),
                ("X-Workspace-Epoch", epoch),
                ("Content-Type", "application/json"),
            ],
            "{}",
        )
        .await;
        assert!(authorized_missing_route.starts_with("HTTP/1.1 404"));

        runtime.shutdown().await;
    }

    async fn install_chat_fixture(runtime: &Runtime) -> tokio::task::JoinHandle<()> {
        use anychat_core::{ProviderService, WorkspaceService};
        use axum::{routing::post, Json, Router};
        use serde_json::{json, Value};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/api", listener.local_addr().unwrap());
        let upstream = tokio::spawn(async move {
            let router = Router::new().route("/api/chat", post(|Json(body): Json<Value>| async move {
                let prompt = body["messages"].as_array().unwrap().last().unwrap()["content"].clone();
                let bytes = async_stream::stream! {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    yield Ok::<_, std::convert::Infallible>(json!({"message":{"thinking":"本地模拟思考。"}}).to_string() + "\n");
                    yield Ok(json!({"message":{"content":prompt}}).to_string() + "\n");
                    yield Ok(json!({"done":true,"done_reason":"stop"}).to_string() + "\n");
                };
                axum::body::Body::from_stream(bytes)
            }));
            axum::serve(listener, router).await.unwrap();
        });
        let service = &runtime.0.infrastructure;
        let provider = service
            .create_provider(
                serde_json::from_value(json!({
                    "name":"Fixture", "baseUrl":address, "protocol":"ollama_chat",
                    "connectionKind":"local", "authKind":"none", "compatOptions":{}
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let model = service
            .add_model(
                provider.id,
                provider.version,
                "fixture:latest".into(),
                "Fixture".into(),
            )
            .await
            .unwrap();
        service
            .set_assistant_model(
                runtime.workspace_info().id,
                anychat_core::AssistantModelUpdate {
                    model_id: Some(model.id),
                    expected_model_revision: 1,
                },
            )
            .await
            .unwrap();
        upstream
    }

    #[tokio::test]
    async fn desktop_chat_api_persists_runs_and_streams_committed_events() {
        let temporary = tempfile::tempdir().unwrap();
        let runtime =
            Runtime::start_desktop(RuntimePlan::desktop(temporary.path().join("workspace")))
                .await
                .unwrap();
        let fixture = install_chat_fixture(&runtime).await;
        let origin = runtime.desktop_origin().unwrap();
        let ticket = runtime.issue_ticket(ApiEntry::Desktop, origin).unwrap();
        let bootstrap = raw_http(
            origin,
            "POST",
            "/api/v1/bootstrap",
            &[("Origin", origin), ("Content-Type", "application/json")],
            &serde_json::json!({ "ticket": ticket.token }).to_string(),
        )
        .await;
        let bootstrap_body: serde_json::Value =
            serde_json::from_str(bootstrap.split_once("\r\n\r\n").unwrap().1).unwrap();
        let token = bootstrap_body["sessionToken"].as_str().unwrap();
        let epoch = bootstrap_body["epoch"].as_str().unwrap();
        let authorization = format!("Bearer {token}");

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let url = Url::parse(origin).unwrap();
        let host = url.host_str().unwrap();
        let port = url.port().unwrap();
        let mut workspace_stream = tokio::net::TcpStream::connect(format!("{host}:{port}"))
            .await
            .unwrap();
        workspace_stream
            .write_all(
                format!(
                    "GET /api/v1/workspace/events HTTP/1.1\r\nHost: {host}:{port}\r\nOrigin: {origin}\r\nAuthorization: {authorization}\r\nAccept: text/event-stream\r\nConnection: keep-alive\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut workspace_bytes = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let mut chunk = [0_u8; 4096];
                let read = workspace_stream.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0, "workspace event stream closed before ready");
                workspace_bytes.extend_from_slice(&chunk[..read]);
                if String::from_utf8_lossy(&workspace_bytes).contains("event: ready") {
                    break;
                }
            }
        })
        .await
        .unwrap();

        let conversation_response = raw_http(
            origin,
            "POST",
            &format!(
                "/api/v1/assistants/{}/conversations",
                runtime.workspace_info().id
            ),
            &[
                ("Origin", origin),
                ("Authorization", &authorization),
                ("X-Workspace-Epoch", epoch),
                ("Content-Type", "application/json"),
            ],
            "{}",
        )
        .await;
        assert!(conversation_response.starts_with("HTTP/1.1 201"));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let mut chunk = [0_u8; 4096];
                let read = workspace_stream.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0, "workspace event stream closed before invalidation");
                workspace_bytes.extend_from_slice(&chunk[..read]);
                if String::from_utf8_lossy(&workspace_bytes).contains("event: invalidate") {
                    break;
                }
            }
        })
        .await
        .unwrap();
        drop(workspace_stream);
        let conversation_body: serde_json::Value =
            serde_json::from_str(conversation_response.split_once("\r\n\r\n").unwrap().1).unwrap();
        let conversation_id = conversation_body["id"].as_str().unwrap();

        let request_id = uuid::Uuid::new_v4();
        let run_body = serde_json::json!({
            "kind": "send",
            "clientRequestId": request_id,
            "expectedConversationVersion": 1,
            "expectedAssistantId": runtime.workspace_info().id,
            "expectedAssistantModelRevision": 2,
            "expectedProviderRevision": 1,
            "expectedModelRouteRevision": 1,
            "text": "验证任务流式提交"
        })
        .to_string();
        let accepted = raw_http(
            origin,
            "POST",
            &format!("/api/v1/conversations/{conversation_id}/runs"),
            &[
                ("Origin", origin),
                ("Authorization", &authorization),
                ("X-Workspace-Epoch", epoch),
                ("Content-Type", "application/json"),
            ],
            &run_body,
        )
        .await;
        assert!(accepted.starts_with("HTTP/1.1 202"));
        assert!(accepted.contains("location: /api/v1/runs/"));
        let accepted_body: serde_json::Value =
            serde_json::from_str(accepted.split_once("\r\n\r\n").unwrap().1).unwrap();
        let run_id = accepted_body["runId"].as_str().unwrap();

        let events = raw_http(
            origin,
            "GET",
            &format!("/api/v1/runs/{run_id}/events"),
            &[
                ("Origin", origin),
                ("Authorization", &authorization),
                ("Accept", "text/event-stream"),
            ],
            "",
        )
        .await;
        assert!(events.starts_with("HTTP/1.1 200"));
        assert!(events.contains("event: snapshot"));
        assert!(events.contains("event: delta"));
        assert!(events.contains("event: terminal"));
        assert!(events.contains("\"reasoning\""));

        let turns = raw_http(
            origin,
            "GET",
            &format!("/api/v1/conversations/{conversation_id}/turns"),
            &[("Origin", origin), ("Authorization", &authorization)],
            "",
        )
        .await;
        assert!(turns.starts_with("HTTP/1.1 200"));
        assert!(turns.contains("验证任务流式提交"));
        assert!(turns.contains("succeeded"));
        assert!(!turns.contains("本地模拟思考。"));
        let meta = raw_http(
            origin,
            "GET",
            "/api/v1/meta",
            &[("Origin", origin), ("Authorization", &authorization)],
            "",
        )
        .await;
        let meta_body: serde_json::Value =
            serde_json::from_str(meta.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert!(meta_body["dataVersion"].as_u64().unwrap() >= 4);
        runtime.shutdown().await;
        fixture.abort();
    }

    #[tokio::test]
    async fn desktop_provider_directory_probe_and_chat_use_a_loopback_upstream() {
        use axum::{
            http::StatusCode,
            response::IntoResponse,
            routing::{get, post},
            Json, Router,
        };
        use serde_json::{json, Value};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_url = format!("http://{}/api", listener.local_addr().unwrap());
        let upstream = tokio::spawn(async move {
            let router = Router::new()
                .route(
                    "/api/tags",
                    get(|| async { Json(json!({"models":[{"name":"fixture:latest"}]})) }),
                )
                .route(
                    "/api/chat",
                    post(|Json(body): Json<Value>| async move {
                        let user = &body["messages"].as_array().unwrap().last().unwrap()["content"];
                        let budget = &body["options"]["num_predict"];
                        let valid = body["model"] == "fixture:latest"
                            && body["stream"] == true
                            && ((user == "请回复：连接成功" && budget == 64)
                                || (user == "你好上游" && body.pointer("/options/num_predict").is_none())
                                || (user == "继续" && budget == 128 && body["messages"] == json!([
                                    {"role":"system","content":"保留指令"},
                                    {"role":"user","content":"你好上游"},
                                    {"role":"assistant","content":"上游回复"},
                                    {"role":"user","content":"继续"}
                                ])));
                        if !valid {
                            return StatusCode::BAD_REQUEST.into_response();
                        }
                        (
                            [("Content-Type", "application/x-ndjson")],
                            concat!(
                                "{\"message\":{\"content\":\"上游回复\"},\"done\":false}\n",
                                "{\"done\":true,\"done_reason\":\"length\",\"prompt_eval_count\":5,\"eval_count\":7}\n",
                            ),
                        )
                            .into_response()
                    }),
                );
            axum::serve(listener, router).await.unwrap();
        });

        let temporary = tempfile::tempdir().unwrap();
        let runtime =
            Runtime::start_desktop(RuntimePlan::desktop(temporary.path().join("workspace")))
                .await
                .unwrap();
        let origin = runtime.desktop_origin().unwrap();
        let ticket = runtime.issue_ticket(ApiEntry::Desktop, origin).unwrap();
        let bootstrap = raw_http(
            origin,
            "POST",
            "/api/v1/bootstrap",
            &[("Origin", origin), ("Content-Type", "application/json")],
            &json!({"ticket": ticket.token}).to_string(),
        )
        .await;
        let bootstrap: Value =
            serde_json::from_str(bootstrap.split_once("\r\n\r\n").unwrap().1).unwrap();
        let authorization = format!("Bearer {}", bootstrap["sessionToken"].as_str().unwrap());
        let headers = [
            ("Origin", origin),
            ("Authorization", authorization.as_str()),
            ("X-Workspace-Epoch", bootstrap["epoch"].as_str().unwrap()),
            ("Content-Type", "application/json"),
        ];
        let request = |method: &'static str, path: String, body: Value, status: &'static str| async move {
            let response = raw_http(origin, method, &path, &headers, &body.to_string()).await;
            assert!(response.starts_with(status), "{method} {path}: {response}");
            serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
        };
        let provider = request(
            "POST",
            "/api/v1/providers".into(),
            json!({
                "name":"Fixture Ollama", "baseUrl":upstream_url, "protocol":"ollama_chat",
                "connectionKind":"local", "authKind":"none", "compatOptions":{}
            }),
            "HTTP/1.1 201",
        )
        .await;
        let provider_path = format!("/api/v1/providers/{}", provider["id"].as_str().unwrap());
        let probe = request(
            "POST",
            format!("{provider_path}/test"),
            json!({}),
            "HTTP/1.1 200",
        )
        .await;
        assert_eq!(probe["status"], "passed");
        let catalog = request(
            "POST",
            format!("{provider_path}/models/refresh"),
            json!({}),
            "HTTP/1.1 200",
        )
        .await;
        assert_eq!(catalog["candidates"][0]["upstreamId"], "fixture:latest");
        let model = request("POST", format!("{provider_path}/models"), json!({
            "expectedProviderVersion":provider["version"], "upstreamId":"fixture:latest", "displayName":"Fixture"
        }), "HTTP/1.1 201").await;
        assert_eq!(model["source"], "discovered");
        let probe = request(
            "POST",
            format!("/api/v1/models/{}/test", model["id"].as_str().unwrap()),
            json!({}),
            "HTTP/1.1 200",
        )
        .await;
        assert_eq!(probe["status"], "passed");
        let options = request(
            "GET",
            "/api/v1/chat-options".into(),
            Value::Null,
            "HTTP/1.1 200",
        )
        .await;
        let model = &options["models"][0];
        assert_eq!(model["chatMode"], "supported");
        assert!(model.get("baseUrl").is_none());
        let assistant_id = runtime.workspace_info().id;
        let assistant = request(
            "PATCH",
            format!("/api/v1/assistants/{assistant_id}/model"),
            json!({"modelId":model["id"],"expectedModelRevision":1}),
            "HTTP/1.1 200",
        )
        .await;
        let conversation = request(
            "POST",
            format!("/api/v1/assistants/{assistant_id}/conversations"),
            json!({}),
            "HTTP/1.1 201",
        )
        .await;
        let accepted = request("POST", format!("/api/v1/conversations/{}/runs", conversation["id"].as_str().unwrap()), json!({
            "kind":"send", "clientRequestId":uuid::Uuid::new_v4(), "expectedConversationVersion":conversation["version"],
            "expectedAssistantId":assistant_id, "expectedAssistantModelRevision":assistant["modelRevision"],
            "modelId":model["id"], "expectedProviderRevision":model["providerRevision"],
            "expectedModelRouteRevision":model["modelRouteRevision"], "text":"你好上游"
        }), "HTTP/1.1 202").await;
        let run_path = format!("/api/v1/runs/{}", accepted["runId"].as_str().unwrap());
        let snapshot = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let state = request("GET", run_path.clone(), Value::Null, "HTTP/1.1 200").await;
                if matches!(state["state"].as_str(), Some("succeeded" | "failed")) {
                    break state;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(snapshot["state"], "succeeded", "{snapshot}");
        assert_eq!(snapshot["text"], "上游回复");
        assert_eq!(snapshot["finishReason"], "length");
        assert_eq!(snapshot["usage"], json!({"inputTokens":5,"outputTokens":7}));
        let conversation_id = conversation["id"].as_str().unwrap();
        let turn_id = snapshot["turnId"].as_str().unwrap();
        let runs_path = format!("/api/v1/conversations/{conversation_id}/runs");
        let task_context = format!("/api/v1/conversations/{conversation_id}/context");
        let mut version = request("GET", task_context.clone(), Value::Null, "HTTP/1.1 200").await
            ["version"]
            .clone();
        let regenerate = json!({
            "kind":"regenerate", "turnId": turn_id, "clientRequestId": uuid::Uuid::new_v4(),
            "expectedConversationVersion":version, "expectedAssistantId":assistant_id,
            "expectedAssistantModelRevision":assistant["modelRevision"], "modelId":model["id"],
            "expectedProviderRevision":model["providerRevision"], "expectedModelRouteRevision":model["modelRouteRevision"],
        });
        let second = request(
            "POST",
            runs_path.clone(),
            regenerate.clone(),
            "HTTP/1.1 202",
        )
        .await;
        let replay = request("POST", runs_path.clone(), regenerate, "HTTP/1.1 202").await;
        assert_eq!(second["runId"], replay["runId"]);
        let version_path = format!("/api/v1/runs/{}", second["runId"].as_str().unwrap());
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let run = request("GET", version_path.clone(), Value::Null, "HTTP/1.1 200").await;
                if matches!(run["state"].as_str(), Some("succeeded" | "failed")) {
                    assert_eq!(run["state"], "succeeded", "{run}");
                    assert_eq!(run["attemptNo"], 2);
                    assert_eq!(run["turnId"], turn_id);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let attempts = request(
            "GET",
            format!("/api/v1/turns/{turn_id}/runs"),
            Value::Null,
            "HTTP/1.1 200",
        )
        .await;
        assert_eq!(attempts["items"].as_array().unwrap().len(), 2);
        version = request("GET", task_context.clone(), Value::Null, "HTTP/1.1 200").await
            ["version"]
            .clone();
        let selection_path = format!("/api/v1/turns/{turn_id}/selection");
        let selection = request(
            "PATCH",
            selection_path.clone(),
            json!({
                "expectedConversationVersion": version, "selectedRunId":snapshot["runId"]
            }),
            "HTTP/1.1 200",
        )
        .await;
        let settings = request("PATCH", task_context.clone(), json!({
            "expectedVersion":selection["conversationVersion"], "systemPrompt":"保留指令", "params":{"maxOutputTokens":128}
        }), "HTTP/1.1 200").await;
        let next = request("POST", runs_path, json!({
            "kind":"send", "clientRequestId":uuid::Uuid::new_v4(), "expectedConversationVersion":settings["version"],
            "expectedAssistantId":assistant_id, "expectedAssistantModelRevision":assistant["modelRevision"],
            "modelId":model["id"], "expectedProviderRevision":model["providerRevision"],
            "expectedModelRouteRevision":model["modelRouteRevision"], "text":"继续"
        }), "HTTP/1.1 202").await;
        let next_path = format!("/api/v1/runs/{}", next["runId"].as_str().unwrap());
        let context = request(
            "GET",
            format!("{next_path}/context"),
            Value::Null,
            "HTTP/1.1 200",
        )
        .await;
        assert_eq!(
            context["items"],
            json!([{"position":0,"sourceTurnId":turn_id,"sourceRunId":snapshot["runId"]}])
        );
        assert_eq!(context["systemPrompt"], "保留指令");
        assert_eq!(context["budget"]["reservedOutputTokens"], 128);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let run = request("GET", next_path.clone(), Value::Null, "HTTP/1.1 200").await;
                if matches!(run["state"].as_str(), Some("succeeded" | "failed")) {
                    assert_eq!(run["state"], "succeeded", "{run}");
                    assert_eq!(run["dispatchState"], "response_observed");
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let version =
            request("GET", task_context, Value::Null, "HTTP/1.1 200").await["version"].clone();
        let locked = request(
            "PATCH",
            selection_path,
            json!({
                "expectedConversationVersion":version, "selectedRunId":second["runId"]
            }),
            "HTTP/1.1 409",
        )
        .await;
        assert_eq!(locked["code"], "TURN_FROZEN");
        runtime.shutdown().await;
        upstream.abort();
    }

    #[tokio::test]
    async fn service_frontend_runs_a_persisted_mock_chat() {
        let temporary = tempfile::tempdir().unwrap();
        let runtime = Runtime::start_service(
            RuntimePlan::service(temporary.path().join("workspace")),
            ServiceListenerConfig {
                backend_port: PortSelection::Automatic,
                frontend_port: PortSelection::Automatic,
                ..ServiceListenerConfig::default()
            },
        )
        .await
        .unwrap();
        let fixture = install_chat_fixture(&runtime).await;
        let origin = runtime
            .frontend_origins()
            .iter()
            .find(|origin| origin.starts_with("http://127.0.0.1:"))
            .unwrap();
        let ticket = runtime.issue_ticket(ApiEntry::Frontend, origin).unwrap();
        let bootstrap = raw_http(
            origin,
            "POST",
            "/api/v1/bootstrap",
            &[("Origin", origin), ("Content-Type", "application/json")],
            &serde_json::json!({ "ticket": ticket.token }).to_string(),
        )
        .await;
        let bootstrap_body: serde_json::Value =
            serde_json::from_str(bootstrap.split_once("\r\n\r\n").unwrap().1).unwrap();
        let authorization = format!(
            "Bearer {}",
            bootstrap_body["sessionToken"].as_str().unwrap()
        );
        let epoch = bootstrap_body["epoch"].as_str().unwrap();
        let conversation = raw_http(
            origin,
            "POST",
            &format!(
                "/api/v1/assistants/{}/conversations",
                runtime.workspace_info().id
            ),
            &[
                ("Origin", origin),
                ("Authorization", &authorization),
                ("X-Workspace-Epoch", epoch),
                ("Content-Type", "application/json"),
            ],
            "{}",
        )
        .await;
        assert!(conversation.starts_with("HTTP/1.1 201"));
        let conversation_body: serde_json::Value =
            serde_json::from_str(conversation.split_once("\r\n\r\n").unwrap().1).unwrap();
        let conversation_id = conversation_body["id"].as_str().unwrap();
        let request = serde_json::json!({
            "kind": "send",
            "clientRequestId": uuid::Uuid::new_v4(),
            "expectedConversationVersion": 1,
            "expectedAssistantId": runtime.workspace_info().id,
            "expectedAssistantModelRevision": 2,
            "expectedProviderRevision": 1,
            "expectedModelRouteRevision": 1,
            "text": "服务模式聊天验证"
        })
        .to_string();
        let accepted = raw_http(
            origin,
            "POST",
            &format!("/api/v1/conversations/{conversation_id}/runs"),
            &[
                ("Origin", origin),
                ("Authorization", &authorization),
                ("X-Workspace-Epoch", epoch),
                ("Content-Type", "application/json"),
            ],
            &request,
        )
        .await;
        assert!(accepted.starts_with("HTTP/1.1 202"));
        let accepted_body: serde_json::Value =
            serde_json::from_str(accepted.split_once("\r\n\r\n").unwrap().1).unwrap();
        let run_id = accepted_body["runId"].as_str().unwrap();
        let events = raw_http(
            origin,
            "GET",
            &format!("/api/v1/runs/{run_id}/events"),
            &[
                ("Origin", origin),
                ("Authorization", &authorization),
                ("Accept", "text/event-stream"),
            ],
            "",
        )
        .await;
        assert!(events.starts_with("HTTP/1.1 200"));
        assert!(events.contains("event: terminal"));
        assert!(events.contains("服务模式聊天验证"));
        runtime.shutdown().await;
        fixture.abort();
    }

    #[tokio::test]
    async fn service_backend_is_loopback_and_frontend_port_can_be_automatic() {
        let temporary = tempfile::tempdir().unwrap();
        let config = ServiceListenerConfig {
            backend_port: PortSelection::Automatic,
            frontend_port: PortSelection::Automatic,
            ..ServiceListenerConfig::default()
        };
        let runtime = Runtime::start_service(
            RuntimePlan::service(temporary.path().join("workspace")),
            config,
        )
        .await
        .unwrap();

        let backend = runtime.backend_origin().unwrap();
        assert!(backend.starts_with("http://127.0.0.1:"));
        assert!(http_status(backend).await.starts_with("HTTP/1.1 200"));
        assert!(runtime
            .frontend_origins()
            .iter()
            .any(|origin| origin.starts_with("http://127.0.0.1:")));
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn non_loopback_service_binding_requires_tls() {
        let temporary = tempfile::tempdir().unwrap();
        let config = ServiceListenerConfig {
            frontend_binding: FrontendBinding::AllIpv4,
            ..ServiceListenerConfig::default()
        };
        let result = Runtime::start_service(
            RuntimePlan::service(temporary.path().join("workspace")),
            config,
        )
        .await;
        assert!(matches!(result, Err(RuntimeError::InvalidConfiguration(_))));
    }

    #[tokio::test]
    async fn service_tls_frontend_accepts_a_trusted_loopback_handshake() {
        let temporary = tempfile::tempdir().unwrap();
        let certificate_path = temporary.path().join("test-cert.pem");
        let key_path = temporary.path().join("test-key.pem");
        std::fs::write(
            &certificate_path,
            include_str!("../tests/fixtures/loopback-cert.pem"),
        )
        .unwrap();
        std::fs::write(
            &key_path,
            include_str!("../tests/fixtures/loopback-key.pem"),
        )
        .unwrap();
        let config = ServiceListenerConfig {
            frontend_port: PortSelection::Automatic,
            backend_port: PortSelection::Automatic,
            frontend_binding: FrontendBinding::AllIpv4,
            tls: Some(TlsFiles {
                certificate: certificate_path,
                private_key: key_path,
            }),
        };
        let runtime = Runtime::start_service(
            RuntimePlan::service(temporary.path().join("workspace")),
            config,
        )
        .await
        .unwrap();
        let origin = runtime
            .frontend_origins()
            .iter()
            .find(|origin| origin.starts_with("https://127.0.0.1:"))
            .unwrap();
        let mut certificate_reader = std::io::BufReader::new(std::io::Cursor::new(include_bytes!(
            "../tests/fixtures/loopback-cert.pem"
        )));
        let certificate = rustls_pemfile::certs(&mut certificate_reader)
            .next()
            .unwrap()
            .unwrap();
        let response = tls_http_status(origin, certificate).await;
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response
            .to_ascii_lowercase()
            .contains("strict-transport-security: max-age=31536000"));
        runtime.shutdown().await;
    }

    async fn http_status(origin: &str) -> String {
        raw_http(origin, "GET", "/api/v1/health", &[], "").await
    }

    #[tokio::test]
    async fn restore_http_rotates_sessions_and_closes_the_old_workspace_stream() {
        use serde_json::{json, Value};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let directory = tempfile::tempdir().unwrap();
        let runtime = Runtime::start_desktop(RuntimePlan::desktop(directory.path().to_path_buf()))
            .await
            .unwrap();
        let origin = runtime.desktop_origin().unwrap();
        let bootstrap = |ticket: IssuedTicket| async move {
            raw_http(
                origin,
                "POST",
                "/api/v1/bootstrap",
                &[("Origin", origin), ("Content-Type", "application/json")],
                &json!({ "ticket": ticket.token }).to_string(),
            )
            .await
        };
        let parse = |response: &str| -> Value {
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
        };
        let session =
            parse(&bootstrap(runtime.issue_ticket(ApiEntry::Desktop, origin).unwrap()).await);
        let other =
            parse(&bootstrap(runtime.issue_ticket(ApiEntry::Desktop, origin).unwrap()).await);
        let pending_ticket = runtime.issue_ticket(ApiEntry::Desktop, origin).unwrap();
        let epoch = session["epoch"].as_str().unwrap();
        let token = format!("Bearer {}", session["sessionToken"].as_str().unwrap());
        let other_token = format!("Bearer {}", other["sessionToken"].as_str().unwrap());
        let headers = [
            ("Origin", origin),
            ("Content-Type", "application/json"),
            ("Authorization", token.as_str()),
            ("X-Workspace-Epoch", epoch),
        ];
        let other_headers = [
            ("Origin", origin),
            ("Content-Type", "application/json"),
            ("Authorization", other_token.as_str()),
            ("X-Workspace-Epoch", epoch),
        ];
        let backup = raw_http(origin, "GET", "/api/v1/backup", &headers, "").await;
        assert!(backup.contains("attachment; filename=\"anychat-workspace-v3.json\""));
        let preview = parse(
            &raw_http(
                origin,
                "POST",
                "/api/v1/restore/preview",
                &headers,
                &parse(&backup).to_string(),
            )
            .await,
        );
        let command = json!({ "restoreId": preview["restoreId"], "expectedWorkspaceDataVersion": preview["workspaceDataVersion"] }).to_string();
        let foreign = raw_http(
            origin,
            "POST",
            "/api/v1/restore/commit",
            &other_headers,
            &command,
        )
        .await;
        assert!(foreign.starts_with("HTTP/1.1 409") && foreign.contains("RESTORE_PREVIEW_CHANGED"));

        let create_path = format!(
            "/api/v1/assistants/{}/conversations",
            runtime.workspace_info().id
        );
        let authority = origin.strip_prefix("http://").unwrap();
        let mut stream = tokio::net::TcpStream::connect(authority).await.unwrap();
        stream.write_all(format!("GET /api/v1/workspace/events HTTP/1.1\r\nHost: {authority}\r\nAuthorization: {token}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let mut initial = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut buffer = [0_u8; 512];
            while !String::from_utf8_lossy(&initial).contains("event: ready") {
                let received = stream.read(&mut buffer).await.unwrap();
                assert!(received > 0);
                initial.extend_from_slice(&buffer[..received]);
            }
        })
        .await
        .unwrap();
        let mut in_flight = tokio::net::TcpStream::connect(authority).await.unwrap();
        in_flight.write_all(format!("POST {create_path} HTTP/1.1\r\nHost: {authority}\r\nOrigin: {origin}\r\nAuthorization: {token}\r\nX-Workspace-Epoch: {epoch}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let mut continued = [0; b"HTTP/1.1 100 Continue\r\n\r\n".len()];
        tokio::time::timeout(Duration::from_secs(3), in_flight.read_exact(&mut continued))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&continued, b"HTTP/1.1 100 Continue\r\n\r\n");
        let restore = raw_http(origin, "POST", "/api/v1/restore/commit", &headers, &command);
        let check_admission = async {
            loop {
                let response =
                    raw_http(origin, "POST", "/api/v1/not-mounted", &headers, "{}").await;
                if response.contains("WORKSPACE_RESTORING") {
                    assert!(response.starts_with("HTTP/1.1 503"));
                    break;
                }
                assert!(response.starts_with("HTTP/1.1 404"), "{response}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            in_flight.write_all(b"{!").await.unwrap();
            let mut rejected = Vec::new();
            in_flight.read_to_end(&mut rejected).await.unwrap();
            assert!(rejected.starts_with(b"HTTP/1.1 400"));
        };
        let (response, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(restore, check_admission)
        })
        .await
        .unwrap();
        let result = parse(&response);
        assert_ne!(result["epoch"], epoch);
        assert_eq!(
            result["dataVersion"],
            preview["workspaceDataVersion"].as_u64().unwrap() + 1
        );
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut Vec::new()))
            .await
            .unwrap()
            .unwrap();
        assert!(raw_http(origin, "POST", &create_path, &headers, "{}")
            .await
            .starts_with("HTTP/1.1 401"));
        assert!(bootstrap(pending_ticket).await.starts_with("HTTP/1.1 401"));
        let renewed =
            parse(&bootstrap(runtime.issue_ticket(ApiEntry::Desktop, origin).unwrap()).await);
        assert_eq!(renewed["epoch"], result["epoch"]);
        assert_eq!(renewed["workspaceId"], session["workspaceId"]);
        let renewed_token = format!("Bearer {}", renewed["sessionToken"].as_str().unwrap());
        let stale = [
            ("Origin", origin),
            ("Content-Type", "application/json"),
            ("Authorization", renewed_token.as_str()),
            ("X-Workspace-Epoch", epoch),
        ];
        let rejection = raw_http(origin, "POST", &create_path, &stale, "{}").await;
        assert!(rejection.starts_with("HTTP/1.1 409") && rejection.contains("WORKSPACE_CHANGED"));
        runtime.shutdown().await;
    }

    async fn raw_http(
        origin: &str,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let url = Url::parse(origin).unwrap();
        let host = url.host_str().unwrap();
        let port = url.port().unwrap();
        let address = format!("{host}:{port}");
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut request =
            format!("{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n");
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        if !body.is_empty() {
            request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        request.push_str("\r\n");
        request.push_str(body);
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        String::from_utf8_lossy(&response).into_owned()
    }

    async fn tls_http_status(
        origin: &str,
        certificate: rustls::pki_types::CertificateDer<'static>,
    ) -> String {
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let url = Url::parse(origin).unwrap();
        let host = url.host_str().unwrap();
        let port = url.port().unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate).unwrap();
        let client = rustls::ClientConfig::builder_with_provider(
            rustls::crypto::aws_lc_rs::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
        let server_name = rustls::pki_types::ServerName::try_from(host.to_owned()).unwrap();
        let stream = tokio::net::TcpStream::connect(format!("{host}:{port}"))
            .await
            .unwrap();
        let mut stream = connector.connect(server_name, stream).await.unwrap();
        stream
            .write_all(
                format!(
                    "GET /api/v1/health HTTP/1.1\r\nHost: {host}:{port}\r\nOrigin: {origin}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        String::from_utf8_lossy(&response).into_owned()
    }
}
