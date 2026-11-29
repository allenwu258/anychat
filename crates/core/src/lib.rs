use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Eq, PartialEq)]
pub enum RuntimeMode {
    Desktop,
    Service,
}

impl RuntimeMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Service => "service",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq)]
pub struct RuntimePlan {
    pub mode: RuntimeMode,
    pub workspace_root: PathBuf,
}

impl RuntimePlan {
    pub fn new(mode: RuntimeMode, workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            mode,
            workspace_root: workspace_root.into(),
        }
    }

    pub fn desktop(workspace_root: impl Into<PathBuf>) -> Self {
        Self::new(RuntimeMode::Desktop, workspace_root)
    }

    pub fn service(workspace_root: impl Into<PathBuf>) -> Self {
        Self::new(RuntimeMode::Service, workspace_root)
    }

    pub fn workspace_path(&self) -> &Path {
        &self.workspace_root
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("invalid runtime plan: {0}")]
    InvalidRuntimePlan(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_modes_have_stable_wire_names() {
        assert_eq!(RuntimeMode::Desktop.as_str(), "desktop");
        assert_eq!(RuntimeMode::Service.as_str(), "service");
    }

    #[test]
    fn runtime_plan_keeps_workspace_path() {
        let plan = RuntimePlan::desktop("data/workspace");
        assert_eq!(plan.workspace_path(), Path::new("data/workspace"));
    }
}
