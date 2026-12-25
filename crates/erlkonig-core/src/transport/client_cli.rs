//! One-shot Faculty client CLI (`workspaces list`, `tools list`, `call TOOL`),
//! shared by the desktop (`erlkonig-mac` / `erlkonig-linux`) and headless
//! (`erlkonig-cli`) executables. Connects only to an already-running owner's
//! explicit loopback URL; never opens a pile, reads a signing key, or launches
//! a service.

use crate::{
    paths::{self, Layout},
    transport::client::{Client, Tool},
};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    io::{Read, Write},
    path::PathBuf,
};

pub const INPUT_LIMIT: usize = 1024 * 1024;

pub const USAGE: &str = "\
erlkonig workspaces list --url http://127.0.0.1:PORT/ [--data-dir ABSOLUTE_PATH] [--output json]
erlkonig tools list --url http://127.0.0.1:PORT/ [--data-dir ABSOLUTE_PATH | --credential-file ABSOLUTE_PATH] [--output json]
erlkonig call TOOL --url http://127.0.0.1:PORT/ [--data-dir ABSOLUTE_PATH | --credential-file ABSOLUTE_PATH] [--workspace LABEL_OR_ID]
    [--json JSON | --json -] [--output json]";

pub const HELP: &str = "\
Erlkonig — explicit client for an already-running owner

  erlkonig workspaces list --url http://127.0.0.1:PORT/ [--data-dir ABSOLUTE_PATH] [--output json]
  erlkonig tools list --url http://127.0.0.1:PORT/ [--data-dir ABSOLUTE_PATH | --credential-file ABSOLUTE_PATH] [--output json]
  erlkonig call TOOL --url http://127.0.0.1:PORT/ [--data-dir ABSOLUTE_PATH | --credential-file ABSOLUTE_PATH] [--workspace LABEL_OR_ID]
      [--json JSON | --json -] [--output json]

Client commands accept --data-dir (the same app directory as the owner) or
--credential-file (one explicit private bearer token file, such as a scoped
immune review credential) and require an already-running owner and its explicit loopback URL.
--json - reads one JSON object from stdin. Default arguments are {}.
--workspace resolves one current label or revision; selection lasts one call.
Without --workspace, an explicit JSON workspace argument is passed unchanged.
Tools and schemas come from the owner; `tools list --output json` shows both.";

#[derive(Debug, PartialEq, Eq)]
pub enum ClientCommand {
    Help,
    Workspaces,
    Tools,
    Call(String),
}

#[derive(Debug, PartialEq, Eq)]
pub struct ClientArgs {
    pub command: ClientCommand,
    pub data_dir: Option<PathBuf>,
    pub credential_file: Option<PathBuf>,
    pub url: Option<String>,
    pub workspace: Option<String>,
    pub json: Option<String>,
    pub output_json: bool,
}

/// Returns true when `args` addresses one of the client subcommands
/// (`workspaces`, `tools`, or `call`), even when client options appear before
/// the subcommand word.
pub fn is_client_command(args: &[OsString]) -> bool {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let Some(word) = arg.to_str() else {
            return false;
        };
        if matches!(
            word,
            "--data-dir" | "--credential-file" | "--url" | "--workspace" | "--json" | "--output"
        ) {
            if iter.next().is_none() {
                return false;
            }
            continue;
        }
        if word == "--help" || word == "-h" {
            continue;
        }
        if word.starts_with('-') {
            return false;
        }
        return matches!(word, "workspaces" | "tools" | "call");
    }
    false
}

pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<ClientArgs> {
    let mut args = args.into_iter();
    let mut words = Vec::new();
    let mut options = BTreeMap::new();
    while let Some(arg) = args.next() {
        let word = arg.to_str().context("command option is not UTF-8")?;
        if word == "--help" || word == "-h" {
            return Ok(ClientArgs {
                command: ClientCommand::Help,
                data_dir: None,
                credential_file: None,
                url: None,
                workspace: None,
                json: None,
                output_json: false,
            });
        }
        if word.starts_with('-') {
            if !matches!(
                word,
                "--data-dir"
                    | "--credential-file"
                    | "--url"
                    | "--workspace"
                    | "--json"
                    | "--output"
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
        ["workspaces", "list"] => ClientCommand::Workspaces,
        ["tools", "list"] => ClientCommand::Tools,
        ["call", name] => ClientCommand::Call((*name).to_owned()),
        _ => bail!("unknown command; use --help"),
    };
    let data_dir = options.remove("--data-dir").map(PathBuf::from);
    let credential_file = options.remove("--credential-file").map(PathBuf::from);
    if data_dir.is_some() && credential_file.is_some() {
        bail!("--data-dir and --credential-file cannot be combined");
    }
    if let Some(path) = &credential_file {
        if !path.is_absolute() {
            bail!("--credential-file must be an absolute path");
        }
        if matches!(command, ClientCommand::Workspaces) {
            bail!("--credential-file applies only to tools list and call");
        }
    }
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
    if !matches!(command, ClientCommand::Call(_)) && (workspace.is_some() || json.is_some()) {
        bail!("--workspace and --json apply only to call");
    }
    Ok(ClientArgs {
        command,
        data_dir,
        credential_file,
        url,
        workspace,
        json,
        output_json,
    })
}

/// Dispatch `workspaces list`, `tools list`, or `call TOOL` when present in
/// `args`. Returns `Ok(None)` when `args` is not a client command so callers
/// can fall through to other CLI verbs. Returns `Ok(Some(false))` when a tool
/// call returned `isError: true` after printing its response.
pub fn try_run(args: &[OsString]) -> Result<Option<bool>> {
    if !is_client_command(args) {
        return Ok(None);
    }
    let parsed = parse(args.iter().cloned())?;
    run_parsed(&parsed).map(Some)
}

/// Execute already-parsed client arguments against an already-running owner.
pub fn run_parsed(args: &ClientArgs) -> Result<bool> {
    if args.command == ClientCommand::Help {
        println!("{HELP}");
        return Ok(true);
    }
    let url = args
        .url
        .as_deref()
        .context("client commands require --url with the running owner's exact loopback URL")?;
    let credential_path = if let Some(path) = &args.credential_file {
        if !path.is_absolute() {
            bail!("--credential-file must be an absolute path");
        }
        path.clone()
    } else {
        let dir = args
            .data_dir
            .clone()
            .map(Ok)
            .unwrap_or_else(paths::default_data_dir)?;
        if !dir.is_absolute() {
            bail!("--data-dir must be an absolute path");
        }
        // A client layout is only the credential location. It resolves no node,
        // opens no pile/key, and creates neither files nor a default owner.
        Layout::new(dir).dir.join("mcp.token")
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let mut client = Client::connect_with_credential_file(&credential_path, url).await?;
        let mut stdout = std::io::stdout().lock();
        let result = execute_with_io(&mut client, args, std::io::stdin(), &mut stdout).await;
        client.close().await;
        result
    })
}

pub async fn execute_with_io(
    client: &mut Client,
    args: &ClientArgs,
    stdin: impl Read,
    stdout: &mut impl Write,
) -> Result<bool> {
    match &args.command {
        ClientCommand::Workspaces => {
            let result = client.call("list_workspaces", json!({})).await?;
            let report = workspace_report(&result)?;
            if args.output_json {
                print_json(stdout, &report)?;
            } else {
                for row in workspaces(&report)? {
                    writeln!(stdout, "{}\t{}", row.workspace, visible(&row.label))?;
                }
                if let Some(unavailable) = report.get("unavailable").and_then(Value::as_array) {
                    for row in unavailable {
                        writeln!(
                            stdout,
                            "{}\t[unavailable] {}",
                            row["workspace"].as_str().unwrap_or("?"),
                            visible(row["reason"].as_str().unwrap_or("unavailable"))
                        )?;
                    }
                }
            }
            Ok(true)
        }
        ClientCommand::Tools => {
            let tools = client.tools().await?;
            if args.output_json {
                print_json(stdout, &tools)?;
            } else {
                for tool in tools {
                    writeln!(
                        stdout,
                        "{}\t{}",
                        visible(&tool.name),
                        visible(tool.description.as_deref().unwrap_or(""))
                    )?;
                }
            }
            Ok(true)
        }
        ClientCommand::Call(name) => {
            // Validate input before even the read-only catalog request.
            let mut arguments = read_arguments(args.json.as_deref(), stdin)?;
            let tools = client.tools().await?;
            let matches: Vec<_> = tools.iter().filter(|tool| tool.name == *name).collect();
            if matches.len() != 1 {
                bail!("tool is absent or ambiguous in this owner's catalog");
            }
            let tool = matches[0];
            if let Some(selector) = &args.workspace {
                validate_workspace_option(tool, &arguments)?;
                let result = client
                    .call("list_workspaces", json!({"selector": selector}))
                    .await?;
                let report = workspace_report(&result)?;
                let id = selected_workspace(&report)?;
                insert_workspace(&mut arguments, id)?;
            }
            require_workspace(tool, &arguments)?;
            let result = client.call(name, arguments).await?;
            let success = result.get("isError").and_then(Value::as_bool) != Some(true);
            if args.output_json {
                print_json(stdout, &result)?;
            } else {
                print_result(stdout, &result)?;
            }
            Ok(success)
        }
        ClientCommand::Help => {
            writeln!(stdout, "{HELP}")?;
            Ok(true)
        }
    }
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

pub fn selected_workspace(report: &Value) -> Result<&str> {
    report["selected_workspace"]
        .as_str()
        .filter(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("owner did not resolve an exact workspace revision")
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

fn read_arguments(input: Option<&str>, stdin: impl Read) -> Result<Value> {
    let value: Value = if input == Some("-") {
        let mut bytes = Vec::new();
        stdin
            .take(INPUT_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > INPUT_LIMIT {
            bail!("JSON input is too large");
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("stdin must contain one JSON object"))?
    } else {
        let input = input.unwrap_or("{}");
        if input.len() > INPUT_LIMIT {
            bail!("JSON input is too large");
        }
        serde_json::from_str(input)
            .map_err(|_| anyhow::anyhow!("--json must contain one JSON object"))?
    };
    if !value.is_object() {
        bail!("tool arguments must be a JSON object");
    }
    Ok(value)
}

fn print_json(stdout: &mut impl Write, value: &impl serde::Serialize) -> Result<()> {
    serde_json::to_writer_pretty(&mut *stdout, value)?;
    writeln!(stdout)?;
    Ok(())
}

fn print_result(stdout: &mut impl Write, result: &Value) -> Result<()> {
    let content = result
        .get("content")
        .and_then(Value::as_array)
        .context("local tool returned no content array")?;
    for item in content {
        if item["type"] == "text" {
            writeln!(
                stdout,
                "{}",
                visible(item["text"].as_str().context("invalid text content")?)
            )?;
        } else {
            // Preserve nontext content metadata and data in structured output.
            print_json(stdout, item)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Bootstrap,
        init,
        node_store::{NodeSettings, NodeStore},
        pile_upgrade::StartupControl,
        runtime::Runtime,
    };
    use std::net::{Ipv4Addr, TcpListener};

    fn os(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    fn tool(schema: Value) -> Tool {
        Tool {
            name: "anything".into(),
            description: None,
            input_schema: schema,
        }
    }

    #[test]
    fn client_command_detection_matches_only_client_verbs() {
        for matched in [
            vec!["workspaces", "list"],
            vec!["tools", "list"],
            vec!["call", "goals_list"],
            vec!["call", "--help"],
            vec!["--data-dir", "/abs", "--url", "http://127.0.0.1:1/", "call", "goals_list"],
            vec!["--output", "json", "tools", "list"],
            vec!["call"],
            vec!["tools"],
            vec!["workspaces", "bogus"],
        ] {
            assert!(is_client_command(&os(&matched)), "{matched:?}");
        }
        for unmatched in [
            vec![],
            vec!["--help"],
            vec!["--version"],
            vec!["mcp-stdio", "--data-dir", "/abs", "--url", "http://127.0.0.1:1/"],
            vec!["mcp-stdio", "--credential", "/abs/call", "--url", "http://127.0.0.1:1/"],
            vec!["--data-dir", "call"],
            vec!["--unknown", "call"],
            vec!["serve"],
            vec!["zooid", "list"],
            vec!["delivery-bind"],
            vec!["delivery-reconcile"],
            vec!["public-key"],
        ] {
            assert!(!is_client_command(&os(&unmatched)), "{unmatched:?}");
        }
    }

    #[test]
    fn parse_and_validation_rules() {
        assert_eq!(
            parse(os(&["call", "--help"])).unwrap().command,
            ClientCommand::Help
        );
        let parsed = parse(os(&[
            "call",
            "knowledge_list",
            "--json",
            "-",
            "--workspace",
            "My work",
            "--output",
            "json",
            "--data-dir",
            "/tmp/app",
            "--url",
            "http://127.0.0.1:9/",
        ]))
        .unwrap();
        assert_eq!(
            parsed,
            ClientArgs {
                command: ClientCommand::Call("knowledge_list".into()),
                data_dir: Some(PathBuf::from("/tmp/app")),
                credential_file: None,
                url: Some("http://127.0.0.1:9/".into()),
                workspace: Some("My work".into()),
                json: Some("-".into()),
                output_json: true,
            }
        );
        let parsed_cred = parse(os(&[
            "call",
            "immune_status",
            "--credential-file",
            "/tmp/app/hosted-mcp/immune-review-01.mcp-token",
            "--url",
            "http://127.0.0.1:9/",
        ]))
        .unwrap();
        assert_eq!(
            parsed_cred.credential_file,
            Some(PathBuf::from("/tmp/app/hosted-mcp/immune-review-01.mcp-token"))
        );
        assert!(parse(os(&[
            "tools",
            "list",
            "--credential-file",
            "/tmp/app/hosted-mcp/immune-review-01.mcp-token",
            "--url",
            "http://127.0.0.1:9/",
        ]))
        .is_ok());
        for bad in [
            vec!["tools", "list", "--workspace", "x"],
            vec!["workspaces", "list", "--json", "{}"],
            vec!["workspaces", "list", "--credential-file", "/tmp/tok"],
            vec!["tools", "list", "--credential-file", "relative.tok"],
            vec!["tools", "list", "--data-dir", "/tmp/app", "--credential-file", "/tmp/tok"],
            vec!["call", "knowledge_list", "--json", "{}", "--json", "{}"],
            vec!["tools", "list", "--output", "yaml"],
            vec!["tools", "list", "--unknown", "x"],
            vec!["call"],
            vec!["tools"],
            vec!["workspaces"],
        ] {
            assert!(parse(os(&bad)).is_err(), "{bad:?}");
        }
        assert!(try_run(&os(&["mcp-stdio"])).unwrap().is_none());
        let missing_url = try_run(&os(&["tools", "list", "--data-dir", "/tmp/nonexistent"]));
        assert!(
            missing_url
                .unwrap_err()
                .to_string()
                .contains("require --url")
        );
        let rel_dir = try_run(&os(&[
            "tools",
            "list",
            "--data-dir",
            "relative",
            "--url",
            "http://127.0.0.1:1/",
        ]));
        assert!(
            rel_dir
                .unwrap_err()
                .to_string()
                .contains("must be an absolute path")
        );
    }

    #[test]
    fn require_authoritative_owner_resolution() {
        let id = "0123456789ABCDEF0123456789ABCDEF";
        assert_eq!(
            selected_workspace(&json!({"selected_workspace": id})).unwrap(),
            id
        );
        assert!(
            selected_workspace(&json!({"workspaces":[{"workspace": id, "label": "same"}]}))
                .is_err()
        );
        assert!(selected_workspace(&json!({"selected_workspace": "same"})).is_err());
    }

    #[test]
    fn schema_drives_selection_and_conflicting_json_is_never_overwritten() {
        let schema =
            json!({"properties":{"workspace":{"type":"string"}},"required":["workspace"]});
        let tool = tool(schema);
        assert!(validate_workspace_option(&tool, &json!({})).is_ok());
        assert!(require_workspace(&tool, &json!({})).is_err());
        let mut arguments = json!({"workspace":"A","other":12});
        assert!(insert_workspace(&mut arguments, "B").is_err());
        assert_eq!(arguments["workspace"], "A");
        insert_workspace(&mut arguments, "A").unwrap();
        assert!(require_workspace(&tool, &arguments).is_ok());
        let node_tool = Tool {
            name: "node_tool".into(),
            description: None,
            input_schema: json!({"properties":{}}),
        };
        assert!(validate_workspace_option(&node_tool, &json!({})).is_err());
        assert!(require_workspace(&node_tool, &json!({})).is_ok());
    }

    #[test]
    fn execute_with_io_lists_workspaces_tools_and_preserves_is_error_status() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("app");
        let node = dir.path().join("node");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&node).unwrap();

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let bootstrap = Bootstrap::new(&node);
        let signer = init::prepare(&bootstrap).unwrap();
        let public = hex::encode(signer.verifying_key().to_bytes());
        let mut store = NodeStore::open(&bootstrap.pile, signer).unwrap();
        let view = store.config().unwrap();
        store
            .put_settings(
                &view,
                &NodeSettings {
                    mcp_port: port,
                    maintenance_enabled: false,
                    relays: Some(Default::default()),
                    mesh_seeds: Default::default(),
                },
            )
            .unwrap();
        store.close().unwrap();

        let locator = crate::config::NodeLocator {
            pile: bootstrap.pile.clone(),
            key: bootstrap.key.clone(),
            expected_signer: public,
        };
        let app_layout = Layout::application(&data).unwrap();
        crate::node_cli::bind(&app_layout, &locator).unwrap();

        let mut runtime =
            Runtime::start_controlled(&app_layout, &StartupControl::new(false)).unwrap();
        let url = runtime.status().mcp_url.expect("owner loopback URL");

        let client_layout = Layout::new(&data);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut client = Client::connect(&client_layout, &url).await.unwrap();

            // 1. tools list --output json
            let args = parse(os(&["tools", "list", "--output", "json"])).unwrap();
            let mut out = Vec::new();
            assert!(execute_with_io(&mut client, &args, &b""[..], &mut out).await.unwrap());
            let tools: Vec<Value> = serde_json::from_slice(&out).unwrap();
            assert!(tools.iter().any(|t| t["name"] == "list_workspaces"));

            // 2. workspaces list --output json
            let args = parse(os(&["workspaces", "list", "--output", "json"])).unwrap();
            let mut out = Vec::new();
            assert!(execute_with_io(&mut client, &args, &b""[..], &mut out).await.unwrap());
            let ws_report: Value = serde_json::from_slice(&out).unwrap();
            assert!(ws_report["workspaces"].is_array());

            // 3. call list_workspaces via --json - (stdin)
            let args = parse(os(&["call", "list_workspaces", "--json", "-", "--output", "json"]))
                .unwrap();
            let mut out = Vec::new();
            assert!(
                execute_with_io(&mut client, &args, &b"{}"[..], &mut out)
                    .await
                    .unwrap()
            );
            let call_res: Value = serde_json::from_slice(&out).unwrap();
            assert_ne!(call_res.get("isError").and_then(Value::as_bool), Some(true));

            // 4. call returning isError: true returns Ok(false) after printing output
            let args = parse(os(&[
                "call",
                "list_workspaces",
                "--json",
                r#"{"selector":"definitely-missing-workspace-label"}"#,
                "--output",
                "json",
            ]))
            .unwrap();
            let mut out = Vec::new();
            let ok = execute_with_io(&mut client, &args, &b""[..], &mut out)
                .await
                .unwrap();
            assert!(!ok, "isError tool result must return Ok(false)");
            let err_res: Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(err_res["isError"], Value::Bool(true));

            client.close().await;
        });

        runtime.finish().unwrap();
    }
}
