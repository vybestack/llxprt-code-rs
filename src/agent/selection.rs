use super::{container, CodingAgent, ContainerSelection};

impl CodingAgent {
    /// Run this agent's tools in the leased environment. Shell stays
    /// enabled only when both the host flag and the grant allow it.
    pub(crate) fn with_container(
        mut self,
        record: container::RegistryRecord,
        lease: std::sync::Arc<container::Lease>,
    ) -> CodingAgent {
        self.allow_shell &= record.grants.iter().any(|g| g == "run_shell_command");
        self.container = Some(ContainerSelection { record, lease });
        self
    }

    /// Tool specs for advertisement: host policy intersected with
    /// container grants when a container is selected.
    pub(crate) fn advertised_tools(&self) -> Vec<crate::tools::ToolSpec> {
        if self.tools_disabled {
            return Vec::new();
        }
        if let Some(spec) = crate::jsonl::host::spec() {
            return vec![spec];
        }
        if super::isolated::selected() {
            let mut specs = crate::tools::tool_specs(false);
            specs.retain(|s| s.name == "write_file");
            for spec in &mut specs {
                spec.description = "Write result.txt once (4096 UTF-8 bytes maximum).".into();
            }
            return specs;
        }
        match &self.container {
            Some(selection) => {
                container::effective_specs(self.allow_shell, &selection.record.grants)
            }
            None => crate::tools::tool_specs(self.allow_shell),
        }
    }

    /// Guest cwd shown to the model in container mode.
    pub(super) fn prompt_cwd(&self) -> &std::path::Path {
        match self.container {
            Some(_) => std::path::Path::new("/workspace"),
            None => &self.cwd,
        }
    }
}
