use anychat_core::RuntimePlan;

#[derive(Debug, Clone)]
pub struct Infrastructure {
    workspace_root: std::path::PathBuf,
}

impl Infrastructure {
    pub fn open(plan: &RuntimePlan) -> Self {
        Self {
            workspace_root: plan.workspace_root.clone(),
        }
    }

    pub fn workspace_root(&self) -> &std::path::Path {
        &self.workspace_root
    }
}
