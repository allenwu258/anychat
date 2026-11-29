use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    str::FromStr,
};

use anychat_runtime::{FrontendBinding, PortSelection, ServiceListenerConfig, TlsFiles};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum PortMode {
    Default,
    Fixed,
    Automatic,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct PortPreference {
    pub mode: PortMode,
    pub port: u16,
}

impl PortPreference {
    pub const fn default_port(port: u16) -> Self {
        Self {
            mode: PortMode::Default,
            port,
        }
    }

    pub fn runtime_selection(self) -> PortSelection {
        match self.mode {
            PortMode::Default => PortSelection::Default,
            PortMode::Fixed => PortSelection::Fixed(self.port),
            PortMode::Automatic => PortSelection::Automatic,
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum FrontendBindPreference {
    Loopback,
    AllIpv4,
    Adapter { id: String, last_ipv4: Ipv4Addr },
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct NetworkAdapter {
    pub id: String,
    pub ipv4: Ipv4Addr,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct LauncherPreferences {
    pub frontend_port: PortPreference,
    pub backend_port: PortPreference,
    pub frontend_bind: FrontendBindPreference,
    pub tls_cert_file: Option<PathBuf>,
    pub tls_key_file: Option<PathBuf>,
}

impl Default for LauncherPreferences {
    fn default() -> Self {
        Self {
            frontend_port: PortPreference::default_port(47_383),
            backend_port: PortPreference::default_port(47_384),
            frontend_bind: FrontendBindPreference::Loopback,
            tls_cert_file: None,
            tls_key_file: None,
        }
    }
}

impl LauncherPreferences {
    pub fn load_or_default(path: &Path) -> (Self, Option<String>) {
        match fs::read_to_string(path) {
            Ok(contents) => match Self::parse(&contents) {
                Ok(preferences) => (preferences, None),
                Err(error) => (
                    Self::default(),
                    Some(format!(
                        "Launcher configuration is invalid. Defaults are loaded. {error}"
                    )),
                ),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => (Self::default(), None),
            Err(error) => (
                Self::default(),
                Some(format!(
                    "Launcher configuration could not be read. Defaults are loaded. {error}"
                )),
            ),
        }
    }

    pub fn parse(source: &str) -> Result<Self, String> {
        let mut section = String::new();
        let mut sections = BTreeMap::<String, BTreeMap<String, String>>::new();
        for (line_number, raw_line) in source.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim().to_ascii_lowercase();
                if section != "launcher" && section != "service" {
                    return Err(format!("unknown section at line {}", line_number + 1));
                }
                sections.entry(section.clone()).or_default();
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                return Err(format!("expected key=value at line {}", line_number + 1));
            };
            if section.is_empty() {
                return Err(format!("key outside a section at line {}", line_number + 1));
            }
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim().to_owned();
            if value.contains(['\r', '\n']) {
                return Err(format!("invalid value at line {}", line_number + 1));
            }
            if sections
                .entry(section.clone())
                .or_default()
                .insert(key, value)
                .is_some()
            {
                return Err(format!("duplicate key at line {}", line_number + 1));
            }
        }

        let launcher = sections.get("launcher").cloned().unwrap_or_default();
        let service = sections.get("service").cloned().unwrap_or_default();
        reject_unknown_keys(&launcher, &["config_version"], "launcher")?;
        reject_unknown_keys(
            &service,
            &[
                "backend_port_mode",
                "backend_port",
                "frontend_port_mode",
                "frontend_port",
                "frontend_bind",
                "frontend_adapter_id",
                "frontend_last_ipv4",
                "tls_cert_file",
                "tls_key_file",
            ],
            "service",
        )?;
        if launcher
            .get("config_version")
            .is_some_and(|value| value != "1")
        {
            return Err("unsupported launcher config_version".into());
        }

        let backend_port =
            parse_port_preference(&service, "backend_port_mode", "backend_port", 47_384)?;
        let frontend_port =
            parse_port_preference(&service, "frontend_port_mode", "frontend_port", 47_383)?;
        let frontend_bind = match service
            .get("frontend_bind")
            .map(String::as_str)
            .unwrap_or("loopback")
        {
            "loopback" => FrontendBindPreference::Loopback,
            "all_ipv4" => FrontendBindPreference::AllIpv4,
            "adapter" => {
                let id = service
                    .get("frontend_adapter_id")
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| "adapter binding is missing frontend_adapter_id".to_owned())?
                    .clone();
                let address = service
                    .get("frontend_last_ipv4")
                    .ok_or_else(|| "adapter binding is missing frontend_last_ipv4".to_owned())?
                    .parse::<Ipv4Addr>()
                    .map_err(|_| "frontend_last_ipv4 is not a valid IPv4 address".to_owned())?;
                FrontendBindPreference::Adapter {
                    id,
                    last_ipv4: address,
                }
            }
            _ => return Err("frontend_bind must be loopback, all_ipv4 or adapter".into()),
        };

        let tls_cert_file = service.get("tls_cert_file").map(PathBuf::from);
        let tls_key_file = service.get("tls_key_file").map(PathBuf::from);
        if tls_cert_file.is_some() != tls_key_file.is_some() {
            return Err("tls_cert_file and tls_key_file must be set together".into());
        }
        Ok(Self {
            backend_port,
            frontend_port,
            frontend_bind,
            tls_cert_file,
            tls_key_file,
        })
    }

    pub fn to_ini(&self) -> String {
        let (binding, adapter) = match &self.frontend_bind {
            FrontendBindPreference::Loopback => ("loopback", None),
            FrontendBindPreference::AllIpv4 => ("all_ipv4", None),
            FrontendBindPreference::Adapter { id, last_ipv4 } => {
                ("adapter", Some((id.as_str(), *last_ipv4)))
            }
        };
        let mut contents = format!(
            "[launcher]\nconfig_version=1\n\n[service]\nbackend_port_mode={}\nbackend_port={}\nfrontend_port_mode={}\nfrontend_port={}\nfrontend_bind={}\n",
            self.backend_port.mode.as_ini(),
            self.backend_port.port,
            self.frontend_port.mode.as_ini(),
            self.frontend_port.port,
            binding,
        );
        if let Some((id, address)) = adapter {
            contents.push_str(&format!(
                "frontend_adapter_id={id}\nfrontend_last_ipv4={address}\n"
            ));
        }
        if let Some(certificate) = &self.tls_cert_file {
            contents.push_str(&format!("tls_cert_file={}\n", certificate.display()));
        }
        if let Some(key) = &self.tls_key_file {
            contents.push_str(&format!("tls_key_file={}\n", key.display()));
        }
        contents
    }

    pub fn save_atomic(&self, path: &Path) -> io::Result<()> {
        let parent = path.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "configuration path has no parent directory",
            )
        })?;
        fs::create_dir_all(parent)?;
        let temporary = path.with_extension(format!("ini.{}.tmp", uuid::Uuid::new_v4()));
        let contents = self.to_ini();
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        let write_result = (|| {
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            atomic_replace(&temporary, path)?;
            Ok::<_, io::Error>(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        write_result
    }

    pub fn runtime_config(
        &self,
        adapters: &[NetworkAdapter],
    ) -> Result<ServiceListenerConfig, String> {
        let frontend_binding = match &self.frontend_bind {
            FrontendBindPreference::Loopback => FrontendBinding::Loopback,
            FrontendBindPreference::AllIpv4 => FrontendBinding::AllIpv4,
            FrontendBindPreference::Adapter { id, last_ipv4 } => {
                let matches: Vec<_> = adapters
                    .iter()
                    .filter(|adapter| adapter.id == *id && adapter.ipv4 == *last_ipv4)
                    .collect();
                if matches.len() != 1 {
                    return Err(format!(
                        "saved adapter {id} at {last_ipv4} is unavailable. Reconfigure the service binding before starting"
                    ));
                }
                FrontendBinding::Address(*last_ipv4)
            }
        };
        Ok(ServiceListenerConfig {
            frontend_port: self.frontend_port.runtime_selection(),
            backend_port: self.backend_port.runtime_selection(),
            frontend_binding,
            tls: self
                .tls_cert_file
                .as_ref()
                .zip(self.tls_key_file.as_ref())
                .map(|(certificate, private_key)| TlsFiles {
                    certificate: certificate.clone(),
                    private_key: private_key.clone(),
                }),
        })
    }
}

impl PortMode {
    fn as_ini(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Fixed => "fixed",
            Self::Automatic => "auto",
        }
    }
}

fn parse_port_preference(
    service: &BTreeMap<String, String>,
    mode_key: &str,
    port_key: &str,
    default_port: u16,
) -> Result<PortPreference, String> {
    let mode = match service
        .get(mode_key)
        .map(String::as_str)
        .unwrap_or("default")
    {
        "default" => PortMode::Default,
        "fixed" => PortMode::Fixed,
        "auto" => PortMode::Automatic,
        _ => return Err(format!("{mode_key} must be default, fixed or auto")),
    };
    let port = service
        .get(port_key)
        .map(|value| {
            u16::from_str(value)
                .map_err(|_| format!("{port_key} must be a TCP port from 1 to 65535"))
        })
        .transpose()?
        .unwrap_or(default_port);
    if port == 0 {
        return Err(format!("{port_key} must be greater than zero"));
    }
    Ok(PortPreference { mode, port })
}

fn reject_unknown_keys(
    values: &BTreeMap<String, String>,
    allowed: &[&str],
    section: &str,
) -> Result<(), String> {
    if let Some(unknown) = values.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("unknown key {unknown} in [{section}]"));
    }
    Ok(())
}

#[cfg(windows)]
fn atomic_replace(source: &Path, destination: &Path) -> io::Result<()> {
    use std::{ffi::OsStr, os::windows::ffi::OsStrExt};
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let source: Vec<u16> = OsStr::new(source).encode_wide().chain(Some(0)).collect();
    let destination: Vec<u16> = OsStr::new(destination)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let result = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn atomic_replace(source: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(source, destination)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_round_trip_and_auto_ports_are_not_persisted_as_runtime_values() {
        let preferences = LauncherPreferences::default();
        let parsed = LauncherPreferences::parse(&preferences.to_ini()).unwrap();
        assert_eq!(parsed, preferences);
        assert_eq!(
            PortPreference {
                mode: PortMode::Automatic,
                port: 47_383,
            }
            .runtime_selection(),
            PortSelection::Automatic
        );
    }

    #[test]
    fn invalid_ini_uses_caller_visible_recovery_error() {
        assert!(LauncherPreferences::parse("[service]\nfrontend_bind=adapter\n").is_err());
        assert!(
            LauncherPreferences::parse("[service]\nbackend_port_mode=fixed\nbackend_port=0\n")
                .is_err()
        );
        assert!(
            LauncherPreferences::parse("[service]\nbackend_port_mode=auto\nbackend_port=0\n")
                .is_err()
        );
        assert!(LauncherPreferences::parse(
            "[service]\nfrontend_bind=loopback\ntls_cert_file=cert.pem\n"
        )
        .is_err());
    }

    #[test]
    fn stale_adapter_selection_does_not_silently_expand_the_listener() {
        let preferences = LauncherPreferences {
            frontend_bind: FrontendBindPreference::Adapter {
                id: "Ethernet".into(),
                last_ipv4: Ipv4Addr::new(192, 168, 1, 30),
            },
            ..LauncherPreferences::default()
        };
        assert!(preferences.runtime_config(&[]).is_err());
    }

    #[test]
    fn saving_replaces_an_existing_configuration_as_one_file_operation() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("launcher.ini");
        fs::write(&path, "broken").unwrap();
        let preferences = LauncherPreferences::default();
        preferences.save_atomic(&path).unwrap();
        assert_eq!(
            LauncherPreferences::parse(&fs::read_to_string(path).unwrap()).unwrap(),
            preferences
        );
    }
}
