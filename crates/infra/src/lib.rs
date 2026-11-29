#[derive(Debug, Clone)]
pub struct Infrastructure {
    workspace_root: std::path::PathBuf,
}

impl Infrastructure {
    pub fn open(workspace_root: &std::path::Path) -> Self {
        Self {
            workspace_root: workspace_root.to_path_buf(),
        }
    }

    pub fn workspace_root(&self) -> &std::path::Path {
        &self.workspace_root
    }
}
