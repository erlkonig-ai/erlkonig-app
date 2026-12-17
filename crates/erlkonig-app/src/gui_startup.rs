//! Explicit local GUI launch options. Replicated facts cannot provision an
//! executor or choose the local tool generation. The default remains off.
use erlkonig_core::{
    paths::{self, Layout},
    runtime::PlacementExecutor,
};
use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

pub const HELP: &str = "erlkonig gui [--data-dir ABSOLUTE_PATH]
    [--zooid-workspace LABEL_OR_ID --zooid-provider PROVIDER --zooid-workdir ABSOLUTE_PATH
     --zooid-tools ABSOLUTE_GENERATION_DIRECTORY]
Without zooid options, the GUI starts no declaration executor.
Provisioning requires all four options and an existing bind-node locator.
The tools directory must contain executable zooid, faculties and secrets.
Use bind-node with the expected public identity before this explicit launch.";

pub struct GuiStartup {
    pub layout: Layout,
    pub executor: Option<PlacementExecutor<String>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    #[test]
    fn gui_defaults_leave_executor_off_and_operator_commands_unchanged() {
        assert!(GuiStartup::parse(&[]).unwrap().unwrap().executor.is_none());
        for command in ["bind-node", "mcp-stdio", "public-key", "--help"] {
            assert!(GuiStartup::parse(&args(&[command])).unwrap().is_none());
        }
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("not-created");
        let startup = GuiStartup::parse(&[
            "gui".into(),
            "--data-dir".into(),
            data.clone().into_os_string(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(startup.layout.dir, data);
        assert!(startup.executor.is_none());
        assert!(!data.exists(), "option parsing must not prepare a node");
    }

    #[test]
    fn gui_partial_duplicate_unknown_and_unbound_executor_options_refuse() {
        for words in [
            vec!["gui", "--zooid-provider", "local"],
            vec!["gui", "--data-dir", "/tmp/a", "--data-dir", "/tmp/b"],
            vec!["gui", "--unknown", "value"],
            vec!["gui", "--data-dir", "relative"],
            vec!["gui", "--zooid-provider"],
        ] {
            assert!(GuiStartup::parse(&args(&words)).is_err(), "{words:?}");
        }
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("unbound");
        let result = GuiStartup::parse(&[
            "gui".into(),
            "--data-dir".into(),
            data.clone().into_os_string(),
            "--zooid-workspace".into(),
            "not-yet-validated".into(),
            "--zooid-provider".into(),
            "local".into(),
            "--zooid-workdir".into(),
            temp.path().into(),
            "--zooid-tools".into(),
            temp.path().into(),
        ]);
        assert!(result.err().unwrap().contains("bind-node identity locator"));
        assert!(!data.exists());
    }
}

impl GuiStartup {
    /// None delegates unchanged operator/transport commands to their existing
    /// handler. Parsing neither creates identity nor opens the pile.
    pub fn parse(args: &[OsString]) -> Result<Option<Self>, String> {
        if !args.is_empty() && args[0] != "gui" {
            return Ok(None);
        }
        let args = if args.is_empty() { args } else { &args[1..] };
        if args.len() % 2 != 0 {
            return Err(format!("every GUI option requires a value\n{HELP}"));
        }
        // Ephemeral argument map, discarded before the owner starts.
        let mut options = BTreeMap::new();
        for pair in args.chunks_exact(2) {
            let name = pair[0].to_str().ok_or("GUI option is not UTF-8")?;
            if !matches!(
                name,
                "--data-dir"
                    | "--zooid-workspace"
                    | "--zooid-provider"
                    | "--zooid-workdir"
                    | "--zooid-tools"
            ) {
                return Err(format!("unknown GUI option {name}"));
            }
            if options.insert(name, pair[1].clone()).is_some() {
                return Err(format!("duplicate GUI option {name}"));
            }
        }
        let data = options
            .remove("--data-dir")
            .map(PathBuf::from)
            .map(Ok)
            .unwrap_or_else(paths::default_data_dir)
            .map_err(|e| e.to_string())?;
        if !data.is_absolute() {
            return Err("GUI data directory must be absolute".into());
        }
        let layout = Layout::application(data).map_err(|e| e.to_string())?;
        let executor = if options.is_empty() {
            None
        } else {
            if options.len() != 4 {
                return Err("GUI executor requires all four --zooid-* options".into());
            }
            let (_, expected) = layout.selected_node().map_err(|e| format!("{e:#}"))?;
            if expected.is_none() {
                return Err("GUI executor requires an existing bind-node identity locator".into());
            }
            let workspace = options.remove("--zooid-workspace").unwrap();
            let provider = options.remove("--zooid-provider").unwrap();
            let workdir = PathBuf::from(options.remove("--zooid-workdir").unwrap());
            let tools = PathBuf::from(options.remove("--zooid-tools").unwrap());
            Some(
                PlacementExecutor::from_local_account(
                    workspace.to_str().ok_or("workspace is not UTF-8")?,
                    workdir,
                    provider.to_str().ok_or("provider is not UTF-8")?,
                )
                .and_then(|executor| executor.with_tools(&tools))
                .map_err(|e| format!("{e:#}"))?,
            )
        };
        Ok(Some(Self { layout, executor }))
    }
}
