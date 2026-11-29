use anychat_core::{RuntimeMode, RuntimePlan};
use anychat_infra::Infrastructure;
use axum::Router;

#[derive(Debug)]
pub struct Runtime {
    plan: RuntimePlan,
    infrastructure: Infrastructure,
}

impl Runtime {
    pub fn new(plan: RuntimePlan) -> Self {
        let infrastructure = Infrastructure::open(&plan);
        Self {
            plan,
            infrastructure,
        }
    }

    pub fn mode(&self) -> RuntimeMode {
        self.plan.mode
    }

    pub fn plan(&self) -> &RuntimePlan {
        &self.plan
    }

    pub fn workspace_root(&self) -> &std::path::Path {
        self.infrastructure.workspace_root()
    }

    pub fn api_router(&self) -> Router {
        anychat_local_api::router(self.plan.mode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_assembles_shared_components() {
        let runtime = Runtime::new(RuntimePlan::desktop("data/workspace"));
        assert_eq!(runtime.mode(), RuntimeMode::Desktop);
        assert_eq!(
            runtime.workspace_root(),
            std::path::Path::new("data/workspace")
        );
    }
}
