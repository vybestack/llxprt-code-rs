//! Tool behaviour that depends on host modules (redaction, profile parsing,
//! provider schemas). Everything else is tested in `llxprt-tools`.

use super::limits::DEFAULT_DIGEST_SIZE_FLOOR;
use super::*;

mod directory_root;
mod redaction;
mod shell;
mod shell_timeouts;

fn cfg(root: &std::path::Path) -> ToolConfig {
    ToolConfig {
        ws: WorkspaceCap::open(root).unwrap(),
        max_output_bytes: 16 * 1024,
        digest_size_floor: DEFAULT_DIGEST_SIZE_FLOOR,
        shell: ShellConfig {
            max_shell_output: 64 * 1024,
            timeouts: ShellTimeoutPolicy {
                default: Some(std::time::Duration::from_secs(60)),
                maximum: Some(std::time::Duration::from_secs(60)),
            },
            allow_shell: false,
            guest_env: Vec::new(),
        },
    }
}

fn run(root: &std::path::Path, name: &str, args: serde_json::Value) -> (bool, String) {
    execute_tool(root, name, args, &cfg(root))
}
