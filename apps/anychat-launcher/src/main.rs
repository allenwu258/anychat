use std::path::PathBuf;

use anychat_core::RuntimePlan;
use anychat_runtime::Runtime;

fn main() {
    let workspace_root = std::env::var_os("ANYCHAT_WORKSPACE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("workspace"));
    let runtime = Runtime::new(RuntimePlan::service(workspace_root));

    println!(
        "AnyChat service launcher skeleton ready for {} mode at {}",
        runtime.mode().as_str(),
        runtime.workspace_root().display()
    );
}
