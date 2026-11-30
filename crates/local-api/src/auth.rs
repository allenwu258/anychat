use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use getrandom::fill;
use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::ApiEntry;

const TICKET_LIFETIME: std::time::Duration = std::time::Duration::from_secs(60);
const SESSION_LIFETIME: std::time::Duration = std::time::Duration::from_secs(8 * 60 * 60);

#[derive(Debug, Clone, Copy, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AccessScope {
    LocalAdmin,
    LanChat,
}

impl AccessScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalAdmin => "local_admin",
            Self::LanChat => "lan_chat",
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BootstrapResponse {
    pub session_token: String,
    pub workspace_id: Uuid,
    pub epoch: Uuid,
    pub api_version: &'static str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MetaResponse {
    pub workspace_id: Uuid,
    pub epoch: Uuid,
    pub api_version: &'static str,
    pub data_version: u64,
    pub access_scope: AccessScope,
}

#[derive(Debug, Error, Clone, Eq, PartialEq)]
pub enum AuthError {
    #[error("bootstrap ticket is invalid or has expired")]
    BootstrapExpired,
    #[error("session is invalid or has expired")]
    SessionExpired,
    #[error("request origin is not authorized")]
    OriginForbidden,
    #[error("workspace epoch does not match the active runtime")]
    WorkspaceChanged,
}

#[derive(Debug, Clone)]
pub struct IssuedTicket {
    pub token: String,
    pub expires_at: Instant,
}

#[derive(Debug, Clone)]
pub struct SessionClaims {
    pub scope: AccessScope,
    pub cancellation: CancellationToken,
    pub(crate) id: Uuid,
    pub(crate) epoch: Uuid,
}

#[derive(Debug)]
struct TicketRecord {
    entry: ApiEntry,
    origin: String,
    scope: AccessScope,
    expires_at: Instant,
}

#[derive(Debug)]
struct SessionRecord {
    id: Uuid,
    entry: ApiEntry,
    origin: String,
    scope: AccessScope,
    expires_at: Instant,
    cancellation: CancellationToken,
}

#[derive(Debug)]
struct AuthState {
    tickets: HashMap<[u8; 32], TicketRecord>,
    sessions: HashMap<[u8; 32], SessionRecord>,
    epoch: Uuid,
    data_version: u64,
}

#[derive(Debug, Clone)]
pub struct AuthService {
    state: Arc<Mutex<AuthState>>,
    workspace_id: Uuid,
    pub(crate) mutations: Arc<RwLock<()>>,
}

impl AuthService {
    pub fn new(workspace_id: Uuid, epoch: Uuid) -> Self {
        Self::new_with_data_version(workspace_id, epoch, 1)
    }

    pub fn new_with_data_version(workspace_id: Uuid, epoch: Uuid, data_version: u64) -> Self {
        Self {
            state: Arc::new(Mutex::new(AuthState {
                tickets: HashMap::new(),
                sessions: HashMap::new(),
                epoch,
                data_version,
            })),
            workspace_id,
            mutations: Arc::new(RwLock::new(())),
        }
    }

    pub fn issue_ticket(
        &self,
        entry: ApiEntry,
        origin: String,
        scope: AccessScope,
    ) -> Result<IssuedTicket, AuthError> {
        let token = random_token()?;
        let expires_at = Instant::now() + TICKET_LIFETIME;
        let mut state = self.state.lock().map_err(|_| AuthError::BootstrapExpired)?;
        prune_expired(&mut state);
        state.tickets.insert(
            digest(&token),
            TicketRecord {
                entry,
                origin,
                scope,
                expires_at,
            },
        );
        Ok(IssuedTicket { token, expires_at })
    }

    pub fn exchange_ticket(
        &self,
        ticket: &str,
        entry: ApiEntry,
        origin: &str,
    ) -> Result<BootstrapResponse, AuthError> {
        let key = digest(ticket);
        let mut state = self.state.lock().map_err(|_| AuthError::BootstrapExpired)?;
        prune_expired(&mut state);
        let record = state.tickets.get(&key).ok_or(AuthError::BootstrapExpired)?;
        if record.entry != entry || record.origin != origin {
            return Err(AuthError::OriginForbidden);
        }

        let record = state
            .tickets
            .remove(&key)
            .ok_or(AuthError::BootstrapExpired)?;
        let session_token = random_token()?;
        state.sessions.insert(
            digest(&session_token),
            SessionRecord {
                id: Uuid::new_v4(),
                entry,
                origin: record.origin,
                scope: record.scope,
                expires_at: Instant::now() + SESSION_LIFETIME,
                cancellation: CancellationToken::new(),
            },
        );

        Ok(BootstrapResponse {
            session_token,
            workspace_id: self.workspace_id,
            epoch: state.epoch,
            api_version: "v1",
        })
    }

    pub fn authenticate(
        &self,
        token: &str,
        entry: ApiEntry,
        origin: Option<&str>,
    ) -> Result<SessionClaims, AuthError> {
        let key = digest(token);
        let mut state = self.state.lock().map_err(|_| AuthError::SessionExpired)?;
        prune_expired(&mut state);
        let record = state.sessions.get(&key).ok_or(AuthError::SessionExpired)?;
        if record.entry != entry {
            return Err(AuthError::SessionExpired);
        }
        if origin.is_some_and(|value| value != record.origin) {
            return Err(AuthError::OriginForbidden);
        }
        Ok(SessionClaims {
            scope: record.scope,
            cancellation: record.cancellation.clone(),
            id: record.id,
            epoch: state.epoch,
        })
    }

    pub fn revoke_origin(&self, entry: ApiEntry, origin: &str) -> usize {
        self.state.lock().map_or(0, |mut state| {
            let before = state.sessions.len();
            state.sessions.retain(|_, session| {
                let keep = session.entry != entry || session.origin != origin;
                if !keep {
                    session.cancellation.cancel();
                }
                keep
            });
            before - state.sessions.len()
        })
    }

    pub fn revoke_lan_sessions(&self) -> usize {
        self.state.lock().map_or(0, |mut state| {
            let before = state.sessions.len();
            state.sessions.retain(|_, session| {
                let keep = session.scope != AccessScope::LanChat;
                if !keep {
                    session.cancellation.cancel();
                }
                keep
            });
            state
                .tickets
                .retain(|_, ticket| ticket.scope != AccessScope::LanChat);
            before - state.sessions.len()
        })
    }

    pub fn revoke_all(&self) -> usize {
        self.state
            .lock()
            .map_or(0, |mut state| revoke_all(&mut state))
    }

    pub(crate) fn rotate_workspace(&self, epoch: Uuid, data_version: u64) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        revoke_all(&mut state);
        state.epoch = epoch;
        state.data_version = data_version;
    }

    pub fn meta_response(&self, scope: AccessScope) -> crate::MetaResponse {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        self.meta(scope, state.epoch, state.data_version)
    }

    pub fn meta_response_with_data_version(
        &self,
        scope: AccessScope,
        data_version: u64,
    ) -> crate::MetaResponse {
        self.meta(scope, self.epoch(), data_version)
    }

    fn meta(&self, scope: AccessScope, epoch: Uuid, data_version: u64) -> crate::MetaResponse {
        crate::MetaResponse {
            workspace_id: self.workspace_id,
            epoch,
            api_version: "v1",
            data_version,
            access_scope: scope,
        }
    }

    pub fn epoch(&self) -> Uuid {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .epoch
    }
}

fn revoke_all(state: &mut AuthState) -> usize {
    let count = state.sessions.len();
    for session in state.sessions.values() {
        session.cancellation.cancel();
    }
    state.sessions.clear();
    state.tickets.clear();
    count
}

fn random_token() -> Result<String, AuthError> {
    let mut bytes = [0_u8; 32];
    fill(&mut bytes).map_err(|_| AuthError::BootstrapExpired)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn prune_expired(state: &mut AuthState) {
    let now = Instant::now();
    state.tickets.retain(|_, ticket| ticket.expires_at > now);
    state.sessions.retain(|_, session| {
        let keep = session.expires_at > now;
        if !keep {
            session.cancellation.cancel();
        }
        keep
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> AuthService {
        AuthService::new(Uuid::new_v4(), Uuid::new_v4())
    }

    #[test]
    fn tickets_are_bound_to_origin_and_consumed_once() {
        let auth = service();
        let ticket = auth
            .issue_ticket(
                ApiEntry::Frontend,
                "https://192.168.1.10:47383".into(),
                AccessScope::LanChat,
            )
            .unwrap();

        assert_eq!(
            auth.exchange_ticket(
                &ticket.token,
                ApiEntry::Frontend,
                "https://192.168.1.11:47383"
            ),
            Err(AuthError::OriginForbidden)
        );

        let exchanged = auth
            .exchange_ticket(
                &ticket.token,
                ApiEntry::Frontend,
                "https://192.168.1.10:47383",
            )
            .unwrap();
        assert!(auth
            .exchange_ticket(
                &ticket.token,
                ApiEntry::Frontend,
                "https://192.168.1.10:47383",
            )
            .is_err());

        assert_eq!(
            auth.authenticate(
                &exchanged.session_token,
                ApiEntry::Frontend,
                Some("https://192.168.1.10:47383"),
            )
            .unwrap()
            .scope,
            AccessScope::LanChat
        );
        assert!(auth
            .authenticate(
                &exchanged.session_token,
                ApiEntry::Backend,
                Some("https://192.168.1.10:47383"),
            )
            .is_err());
    }

    #[test]
    fn revoking_lan_sessions_does_not_revoke_local_admin() {
        let auth = service();
        let lan_ticket = auth
            .issue_ticket(
                ApiEntry::Frontend,
                "https://192.168.1.10:47383".into(),
                AccessScope::LanChat,
            )
            .unwrap();
        let lan = auth
            .exchange_ticket(
                &lan_ticket.token,
                ApiEntry::Frontend,
                "https://192.168.1.10:47383",
            )
            .unwrap();
        let local_ticket = auth
            .issue_ticket(
                ApiEntry::Backend,
                "http://127.0.0.1:47384".into(),
                AccessScope::LocalAdmin,
            )
            .unwrap();
        let local = auth
            .exchange_ticket(
                &local_ticket.token,
                ApiEntry::Backend,
                "http://127.0.0.1:47384",
            )
            .unwrap();

        let cancellation = auth
            .authenticate(
                &lan.session_token,
                ApiEntry::Frontend,
                Some("https://192.168.1.10:47383"),
            )
            .unwrap()
            .cancellation;
        assert_eq!(auth.revoke_lan_sessions(), 1);
        assert!(cancellation.is_cancelled());
        assert!(auth
            .authenticate(
                &lan.session_token,
                ApiEntry::Frontend,
                Some("https://192.168.1.10:47383"),
            )
            .is_err());
        assert!(auth
            .authenticate(
                &local.session_token,
                ApiEntry::Backend,
                Some("http://127.0.0.1:47384"),
            )
            .is_ok());
    }
}
