use anyhow::{Context, Result, bail};
use erlkonig_core::transport::client::Tool;
use serde::Deserialize;
use serde_json::Value;
use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

pub const INPUT_LIMIT: usize = 1024 * 1024;
pub const HELP: &str = "Erlkonig — foreground owner and Faculty client

  erlkonig erp --help
  erlkonig discord-live --help
  erlkonig mcp-stdio --data-dir DIR --url LOOPBACK [--delivery-credential-file PRIVATE_PATH]
  erlkonig delivery-bind --data-dir DIR [--profile NAME] --conversation ID [--credential-file NEW_PATH] [--run ID] [--replaces BINDING]
      claude-channel requires --credential-file. codex-app-server omits it.
  erlkonig --version
  erlkonig cutover project-config --data-dir ABSOLUTE_PATH --manifest FILE [--mint] [--apply]
      The /38 cutover (C6) on a stopped, switched node: project its legacy
      configuration into its keyed configuration. Dry run unless --apply.
  erlkonig serve [--data-dir ABSOLUTE_PATH]
      [--zooid-workspace ID --zooid-provider PROVIDER --zooid-workdir ABSOLUTE_PATH
       [--local-mind ABSOLUTE_JSON_PATH]]
      [--wemm-models SPEC[,SPEC...] [--wemm-copy-weights 0|1]
       [--wemm-poll SECS] [--wemm-max-bound N] [--wemm-copy-min-free BYTES]]
      [--tier1-watcher-socket ABSOLUTE_PATH]
      [--discord-live-config ABSOLUTE_JSON_PATH]
  erlkonig workspaces list --url http://127.0.0.1:PORT/ [--output json]
  erlkonig tools list --url http://127.0.0.1:PORT/ [--output json]
  erlkonig call TOOL --url http://127.0.0.1:PORT/ [--workspace LABEL_OR_ID]
      [--json JSON | --json -] [--output json]

Owner and Faculty client commands accept --data-dir (the same app directory as the owner).
Client commands require an already-running owner and its explicit URL.
--json - reads one JSON object from stdin. Default arguments are {}.
--workspace resolves one current label or revision; selection lasts one call.
Without --workspace, an explicit JSON workspace argument is passed unchanged.
Tools and schemas come from the owner; `tools list --output json` shows both.
serve stays in the foreground until Ctrl-C or SIGTERM. On Linux, SIGUSR1
also requests a clean stop, including during CUDA compilation when NVRTC
can temporarily take over SIGINT and SIGTERM. serve uses the same node,
workspaces and locks as the desktop app. GUI prompts are unavailable; storage
upgrades needing approval are refused. No command installs a daemon.
The three --zooid-* options provision one Linux node to realise declarations
addressed to its signing identity in an exact workspace revision. Provider
credentials and launcher configuration come from the local service account.";

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    Serve,
    Workspaces,
    Tools,
    Call(String),
}
pub struct Args {
    pub command: Command,
    pub data_dir: Option<PathBuf>,
    pub url: Option<String>,
    pub workspace: Option<String>,
    pub json: Option<String>,
    pub output_json: bool,
    pub zooids: Option<Zooids>,
    pub wemm: Option<erlkonig_core::runtime::WemmUpkeepConfig>,
    pub tier1_watcher_socket: Option<PathBuf>,
    pub discord_live_config: Option<PathBuf>,
}

pub struct Zooids {
    pub workspace: String,
    pub provider: String,
    pub workdir: PathBuf,
    pub local_mind: Option<PathBuf>,
}

pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Args> {
    let mut args = args.into_iter();
    let mut words = Vec::new();
    let mut options = BTreeMap::new();
    while let Some(arg) = args.next() {
        let word = arg.to_str().context("command option is not UTF-8")?;
        if word == "--help" || word == "-h" || word == "--version" {
            return Ok(Args {
                command: if word == "--version" {
                    Command::Version
                } else {
                    Command::Help
                },
                data_dir: None,
                url: None,
                workspace: None,
                json: None,
                output_json: false,
                zooids: None,
                wemm: None,
                tier1_watcher_socket: None,
                discord_live_config: None,
            });
        }
        if word.starts_with('-') {
            if !matches!(
                word,
                "--data-dir" | "--url" | "--workspace" | "--json" | "--output"
                    | "--zooid-workspace" | "--zooid-provider" | "--zooid-workdir" | "--local-mind"
                    | "--wemm-models" | "--wemm-copy-weights" | "--wemm-poll"
                    | "--wemm-max-bound" | "--wemm-copy-min-free"
                    | "--tier1-watcher-socket" | "--discord-live-config"
            ) {
                bail!("unknown option; use --help");
            }
            let value = args.next().context("option requires a value")?;
            if options.insert(word.to_owned(), value).is_some() {
                bail!("duplicate option {word}");
            }
        } else {
            words.push(word.to_owned());
        }
    }
    let command = match words
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => Command::Help,
        ["serve"] => Command::Serve,
        ["workspaces", "list"] => Command::Workspaces,
        ["tools", "list"] => Command::Tools,
        ["call", name] => Command::Call((*name).to_owned()),
        _ => bail!("unknown command; use --help"),
    };
    let data_dir = options.remove("--data-dir").map(PathBuf::from);
    let mut text = |name| -> Result<Option<String>> {
        options
            .remove(name)
            .map(|value| {
                value
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("option value must be UTF-8"))
            })
            .transpose()
    };
    let url = text("--url")?;
    let workspace = text("--workspace")?;
    let json = text("--json")?;
    let output_json = match text("--output")?.as_deref() {
        None => false,
        Some("json") => true,
        _ => bail!("--output supports json"),
    };
    let wemm_raw = (
        text("--wemm-models")?,
        text("--wemm-copy-weights")?,
        text("--wemm-poll")?,
        text("--wemm-max-bound")?,
        text("--wemm-copy-min-free")?,
    );
    let zooid_workspace = text("--zooid-workspace")?;
    let zooid_provider = text("--zooid-provider")?;
    let zooids = match (
        zooid_workspace,
        zooid_provider,
        options.remove("--zooid-workdir"),
        options.remove("--local-mind"),
    ) {
        (None, None, None, None) => None,
        (Some(workspace), Some(provider), Some(workdir), local_mind) if command == Command::Serve => Some(Zooids {
            workspace,
            provider,
            workdir: workdir.into(),
            local_mind: local_mind.map(PathBuf::from),
        }),
        _ => bail!("serve requires all three --zooid-* options to provision placement"),
    };
    if !matches!(command, Command::Call(_)) && (workspace.is_some() || json.is_some()) {
        bail!("--workspace and --json apply only to call");
    }
    let wemm = match wemm_raw {
        (None, None, None, None, None) => None,
        (Some(models), copy_weights, poll, max_bound, copy_min_free) if command == Command::Serve => {
            let copy_weights = match copy_weights.as_deref() {
                None | Some("0") | Some("false") => false,
                Some("1") | Some("true") => true,
                Some(other) => bail!("--wemm-copy-weights must be 0, 1, false, or true; got {other:?}"),
            };
            let poll_secs = match poll {
                None => 60u64,
                Some(v) => v.parse::<u64>().context("--wemm-poll must be a positive integer number of seconds")?,
            };
            let max_bound = match max_bound {
                None => 1usize,
                Some(v) => v.parse::<usize>().context("--wemm-max-bound must be a positive integer")?,
            };
            let copy_min_free_bytes = match copy_min_free {
                None => None,
                Some(v) => Some(v.parse::<u64>().context("--wemm-copy-min-free must be a decimal byte count")?),
            };
            let cfg = erlkonig_core::runtime::WemmUpkeepConfig {
                models,
                copy_weights,
                copy_min_free_bytes,
                poll_interval: std::time::Duration::from_secs(poll_secs),
                max_bound,
            };
            cfg.validate_basic()?;
            Some(cfg)
        }
        _ => bail!("--wemm-* options require --wemm-models on serve"),
    };
    let tier1_watcher_socket = options.remove("--tier1-watcher-socket").map(PathBuf::from);
    if let Some(path) = &tier1_watcher_socket {
        if command != Command::Serve {
            bail!("--tier1-watcher-socket applies only to serve");
        }
        if !path.is_absolute() {
            bail!("--tier1-watcher-socket must be an absolute path");
        }
    }
    let discord_live_config = options.remove("--discord-live-config").map(PathBuf::from);
    if let Some(path) = &discord_live_config {
        if command != Command::Serve {
            bail!("--discord-live-config applies only to serve");
        }
        if !path.is_absolute() {
            bail!("--discord-live-config must be an absolute path");
        }
    }
    if command == Command::Serve && (url.is_some() || output_json) {
        bail!("serve uses the configured endpoint and prints its actual URL");
    }
    Ok(Args {
        command,
        data_dir,
        url,
        workspace,
        json,
        output_json,
        zooids,
        wemm,
        tier1_watcher_socket,
        discord_live_config,
    })
}

#[derive(Deserialize)]
pub struct Workspace {
    pub workspace: String,
    pub label: String,
}

pub fn workspace_report(result: &Value) -> Result<Value> {
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        bail!("list_workspaces failed; inspect the running owner's configuration");
    }
    let content = result
        .get("content")
        .and_then(Value::as_array)
        .context("invalid workspace response")?;
    let [item] = content.as_slice() else {
        bail!("unexpected workspace response");
    };
    if item["type"] != "text" {
        bail!("unexpected workspace response type");
    }
    serde_json::from_str(item["text"].as_str().context("missing workspace report")?)
        .map_err(|_| anyhow::anyhow!("invalid workspace report"))
}

pub fn workspaces(report: &Value) -> Result<Vec<Workspace>> {
    serde_json::from_value(
        report
            .get("workspaces")
            .cloned()
            .context("missing workspaces")?,
    )
    .map_err(|_| anyhow::anyhow!("invalid workspace rows"))
}

pub fn resolve_workspace(report: &Value, selector: &str) -> Result<String> {
    let rows = workspaces(report)?;
    // Exact IDs and exact labels share one unambiguous match set. A label
    // which equals another row's ID must not silently choose either row.
    let matches: Vec<_> = rows
        .iter()
        .filter(|row| row.workspace == selector || row.label == selector)
        .collect();
    match matches.as_slice() {
        [row] => Ok(row.workspace.clone()),
        [] => bail!("workspace not found among current available revisions; list workspaces again"),
        _ => bail!("workspace selector is ambiguous; use a unique current revision ID"),
    }
}

pub fn validate_workspace_option(tool: &Tool, arguments: &Value) -> Result<()> {
    if tool
        .input_schema
        .pointer("/properties/workspace/type")
        .and_then(Value::as_str)
        != Some("string")
    {
        bail!("this tool does not advertise a string workspace argument");
    }
    if arguments.get("workspace").is_some_and(|v| !v.is_string()) {
        bail!("JSON workspace must be a string");
    }
    Ok(())
}

pub fn insert_workspace(arguments: &mut Value, workspace: &str) -> Result<()> {
    let object = arguments
        .as_object_mut()
        .context("arguments must be an object")?;
    if object
        .get("workspace")
        .is_some_and(|value| value.as_str() != Some(workspace))
    {
        bail!("--workspace conflicts with the JSON workspace argument");
    }
    object.insert("workspace".into(), Value::String(workspace.into()));
    Ok(())
}

pub fn require_workspace(tool: &Tool, arguments: &Value) -> Result<()> {
    let required = tool
        .input_schema
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|values| values.iter().any(|value| value == "workspace"));
    if required && !arguments.get("workspace").is_some_and(Value::is_string) {
        bail!("this tool requires --workspace or an explicit JSON workspace argument");
    }
    Ok(())
}

/// Prevent terminal control sequences from owner-authored human text. JSON
/// output preserves content with JSON's escaping for machine consumers.
pub fn visible(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn args(text: &[&str]) -> Result<Args> {
        parse(text.iter().map(|word| OsString::from(*word)))
    }
    fn tool(schema: Value) -> Tool {
        Tool {
            name: "anything".into(),
            description: None,
            input_schema: schema,
        }
    }
    #[test]
    fn explicit_ownership_and_bounded_command_surface() {
        assert_eq!(args(&[]).unwrap().command, Command::Help);
        assert_eq!(args(&["--version"]).unwrap().command, Command::Version);
        assert_eq!(args(&["serve"]).unwrap().command, Command::Serve);
        for words in [
            vec!["serve", "--url", "http://127.0.0.1:1/"],
            vec!["serve", "--zooid-workspace", "workspace"],
            vec!["tools", "list", "--workspace", "x"],
            vec!["call", "knowledge_list", "--json", "{}", "--json", "{}"],
            vec!["daemon"],
        ] {
            assert!(args(&words).is_err());
        }
        let parsed = args(&[
            "call",
            "knowledge_list",
            "--json",
            "-",
            "--workspace",
            "My work",
            "--output",
            "json",
        ])
        .unwrap();
        assert_eq!(parsed.workspace.as_deref(), Some("My work"));
        assert!(parsed.output_json);

        let options = [
            "--zooid-workspace",
            "workspace",
            "--zooid-provider",
            "codex",
            "--zooid-workdir",
            "/work",
        ];
        let parsed = args(&[&["serve"][..], &options].concat()).unwrap();
        let zooids = parsed.zooids.unwrap();
        assert_eq!(zooids.workspace, "workspace");
        assert_eq!(zooids.provider, "codex");
        assert_eq!(zooids.workdir, PathBuf::from("/work"));
        let with_mind = [&["serve"][..], &options, &["--local-mind", "/provision/mini.json"]].concat();
        assert_eq!(args(&with_mind).unwrap().zooids.unwrap().local_mind, Some(PathBuf::from("/provision/mini.json")));
        assert!(args(&["serve", "--local-mind", "/provision/mini.json"]).is_err());
        assert!(args(&[&["tools", "list"][..], &options].concat()).is_err());

        let parsed = args(&[
            "serve",
            "--wemm-models",
            "a03d075c3cc31e5644b80dda054d0d59ec5b6c898cae1305143de055b0fb75e7/25A3305015AC1B827E7856DE37DBF723/w4a4-vw4a16",
            "--wemm-copy-weights",
            "1",
            "--wemm-poll",
            "45",
        ])
        .unwrap();
        let wemm = parsed.wemm.unwrap();
        assert!(wemm.copy_weights);
        assert_eq!(wemm.poll_interval, std::time::Duration::from_secs(45));
        assert_eq!(wemm.max_bound, 1);
        assert!(args(&["serve", "--wemm-copy-weights", "1"]).is_err());
        assert!(args(&["tools", "list", "--wemm-models", "root/profile"]).is_err());

        let parsed = args(&["serve", "--tier1-watcher-socket", "/run/user/1000/tier1.sock"]).unwrap();
        assert_eq!(
            parsed.tier1_watcher_socket,
            Some(PathBuf::from("/run/user/1000/tier1.sock"))
        );
        assert!(args(&["serve", "--tier1-watcher-socket", "relative.sock"]).is_err());
        assert!(args(&["tools", "list", "--tier1-watcher-socket", "/run/tier1.sock"]).is_err());
        assert_eq!(
            args(&["serve", "--discord-live-config", "/etc/erlkonig/discord-live.json"])
                .unwrap()
                .discord_live_config,
            Some(PathBuf::from("/etc/erlkonig/discord-live.json"))
        );
        assert!(args(&["serve", "--discord-live-config", "relative.json"]).is_err());
        assert!(args(&["tools", "list", "--discord-live-config", "/etc/discord.json"]).is_err());
    }
    #[test]
    fn ambiguous_labels_and_id_label_collisions_refuse_selection() {
        let report = json!({"workspaces":[{"workspace":"A","label":"same"},{"workspace":"B","label":"same"}]});
        assert!(resolve_workspace(&report, "same").is_err());
        assert_eq!(resolve_workspace(&report, "A").unwrap(), "A");
        assert!(resolve_workspace(&report, "missing").is_err());
        let report =
            json!({"workspaces":[{"workspace":"A","label":"B"},{"workspace":"B","label":"other"}]});
        assert!(resolve_workspace(&report, "B").is_err());
    }
    #[test]
    fn schema_drives_selection_and_conflicting_json_is_never_overwritten() {
        let schema = json!({"properties":{"workspace":{"type":"string"}},"required":["workspace"]});
        let tool = tool(schema);
        assert!(validate_workspace_option(&tool, &json!({})).is_ok());
        assert!(require_workspace(&tool, &json!({})).is_err());
        let mut arguments = json!({"workspace":"A","other":12});
        assert!(insert_workspace(&mut arguments, "B").is_err());
        assert_eq!(arguments["workspace"], "A");
        insert_workspace(&mut arguments, "A").unwrap();
        assert!(require_workspace(&tool, &arguments).is_ok());
        let tool = Tool {
            name: "node_tool".into(),
            description: None,
            input_schema: json!({"properties":{}}),
        };
        assert!(validate_workspace_option(&tool, &json!({})).is_err());
        assert!(require_workspace(&tool, &json!({})).is_ok());
    }
}
