use anyhow::{Context, Result, bail};
use erlkonig_core::transport::client_cli::{self, ClientArgs, ClientCommand};
use erlkonig_core::workspace_dispatch::BuiltinExclusions;
use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

pub const HELP: &str = "Erlkonig — foreground owner and Faculty client

  erlkonig erp --help
  erlkonig zooid --help
  erlkonig discord-live --help
  erlkonig rust-kit --help
  erlkonig update --help
  erlkonig mcp-stdio --data-dir DIR --url LOOPBACK [--delivery-credential-file PRIVATE_PATH]
  erlkonig delivery-bind --data-dir DIR [--profile NAME] --conversation ID [--credential-file NEW_PATH] [--run ID] [--replaces BINDING]
      claude-channel requires --credential-file. codex-app-server omits it.
  erlkonig delivery-reconcile --data-dir DIR --profile NAME --delivery ID --binding ID --workspace ID --run ID --conversation ID [--pile PATH]
      Explicitly withdraw a fenced Prepared + Offered Spawn delivery by its original tuple.
  erlkonig --version
  erlkonig cutover project-config --data-dir ABSOLUTE_PATH --manifest FILE [--mint] [--apply]
      The /38 cutover (C6) on a stopped, switched node: project its legacy
      configuration into its keyed configuration. Dry run unless --apply.
  erlkonig cutover serve --data-dir ABSOLUTE_PATH --manifest FILE
      Verify the switched identity before starting the /38 peer with maintenance off.
  erlkonig serve [--data-dir ABSOLUTE_PATH]
      [--zooid-workspace LABEL_OR_ID --zooid-provider PROVIDER --zooid-workdir ABSOLUTE_PATH
       [--zooid-mcp-workspace LABEL_OR_ID]...
       [--local-mind ABSOLUTE_JSON_PATH]]
      [--wemm-models SPEC[,SPEC...] [--wemm-copy-weights 0|1]
       [--wemm-poll SECS] [--wemm-max-bound N] [--wemm-copy-min-free BYTES]
       [--wemm-voice-yield-quiet SECS]]
      [--tier1-watcher-socket ABSOLUTE_PATH]
      [--immune-tier2-config ABSOLUTE_JSON_PATH]
      [--models-collection blake3:HEX]
      [--discord-live-config ABSOLUTE_JSON_PATH]
      [--room-hearing-config ABSOLUTE_JSON_PATH]
      [--gaze-reflex-config ABSOLUTE_JSON_PATH]
      [--periodic-tools-config ABSOLUTE_JSON_PATH]
      [--rust-kits-dir ABSOLUTE_PATH]
      [--exclude-builtins NAME[,NAME...]]...
      [--rustc-analyzer ABSOLUTE_PATH [--rustc-sysroot ABSOLUTE_PATH]]
  erlkonig workspaces list --url http://127.0.0.1:PORT/ [--output json]
  erlkonig tools list --url http://127.0.0.1:PORT/ [--credential-file ABSOLUTE_PATH] [--output json]
  erlkonig call TOOL --url http://127.0.0.1:PORT/ [--credential-file ABSOLUTE_PATH] [--workspace LABEL_OR_ID]
      [--json JSON | --json -] [--output json]

Owner and Faculty client commands accept --data-dir (the same app directory as the owner).
Client commands require an already-running owner and its explicit URL.
--json - reads one JSON object from stdin. Default arguments are {}.
--workspace resolves one current label or revision; selection lasts one call.
Without --workspace, an explicit JSON workspace argument is passed unchanged.
Tools and schemas come from the owner; `tools list --output json` shows both.
--exclude-builtins removes ordinary workspace MCP handlers until a guest is
selected. Withdrawal leaves the name unavailable. Scoped zooid and resident
catalogs are separate. Retiring habit_add disables host script_path input.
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
    Client(ClientArgs),
}

pub struct Args {
    pub command: Command,
    pub data_dir: Option<PathBuf>,
    pub zooids: Option<Zooids>,
    pub wemm: Option<erlkonig_core::runtime::WemmUpkeepConfig>,
    pub tier1_watcher_socket: Option<PathBuf>,
    pub immune_tier2_config: Option<PathBuf>,
    pub models_collection: Option<erlkonig_core::pile_upgrade::ModelsCollectionHandle>,
    pub discord_live_config: Option<PathBuf>,
    pub room_hearing_config: Option<PathBuf>,
    pub gaze_reflex_config: Option<PathBuf>,
    pub periodic_tools_config: Option<PathBuf>,
    pub excluded_builtins: BuiltinExclusions,
    pub rust_kits_dir: Option<PathBuf>,
    pub rustc_analyzer: Option<erlkonig_core::code_analyze::RustcAnalyzerConfig>,
}

pub struct Zooids {
    pub workspace: String,
    pub extra_mcp_workspaces: Vec<String>,
    pub provider: String,
    pub workdir: PathBuf,
    pub local_mind: Option<PathBuf>,
}

fn bare(command: Command) -> Args {
    Args {
        command,
        data_dir: None,
        zooids: None,
        wemm: None,
        tier1_watcher_socket: None,
        immune_tier2_config: None,
        models_collection: None,
        discord_live_config: None,
        room_hearing_config: None,
        gaze_reflex_config: None,
        periodic_tools_config: None,
        excluded_builtins: BuiltinExclusions::default(),
        rust_kits_dir: None,
        rustc_analyzer: None,
    }
}

fn has_client_version_flag(raw: &[OsString]) -> bool {
    let mut iter = raw.iter();
    while let Some(arg) = iter.next() {
        let Some(word) = arg.to_str() else {
            continue;
        };
        if matches!(
            word,
            "--data-dir" | "--credential-file" | "--url" | "--workspace" | "--json" | "--output"
        ) {
            let _ = iter.next();
            continue;
        }
        if word == "--version" {
            return true;
        }
    }
    false
}

pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Args> {
    let raw: Vec<OsString> = args.into_iter().collect();
    if client_cli::is_client_command(&raw) {
        if has_client_version_flag(&raw) {
            return Ok(bare(Command::Version));
        }
        let client = client_cli::parse(raw)?;
        if client.command == ClientCommand::Help {
            return Ok(bare(Command::Help));
        }
        return Ok(bare(Command::Client(client)));
    }

    let mut args = raw.into_iter();
    let mut words = Vec::new();
    let mut options = BTreeMap::new();
    let mut excluded_builtins = Vec::new();
    let mut zooid_mcp_workspaces = Vec::new();
    while let Some(arg) = args.next() {
        let word = arg.to_str().context("command option is not UTF-8")?;
        if word == "--help" || word == "-h" || word == "--version" {
            return Ok(bare(if word == "--version" {
                Command::Version
            } else {
                Command::Help
            }));
        }
        if word.starts_with('-') {
            if matches!(word, "--zooid-mcp-workspace" | "--exclude-builtins") {
                let value = args
                    .next()
                    .context("option requires a value")?
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("option value must be UTF-8"))?;
                if word == "--exclude-builtins" {
                    excluded_builtins.extend(value.split(',').map(str::to_owned));
                    continue;
                }
                if value.trim().is_empty() {
                    bail!("--zooid-mcp-workspace requires a non-empty workspace label or ID");
                }
                zooid_mcp_workspaces.push(value);
                continue;
            }
            if !matches!(
                word,
                "--data-dir"
                    | "--url"
                    | "--workspace"
                    | "--json"
                    | "--output"
                    | "--zooid-workspace"
                    | "--zooid-provider"
                    | "--zooid-workdir"
                    | "--local-mind"
                    | "--wemm-models"
                    | "--wemm-copy-weights"
                    | "--wemm-poll"
                    | "--wemm-max-bound"
                    | "--wemm-copy-min-free"
                    | "--wemm-voice-yield-quiet"
                    | "--tier1-watcher-socket"
                    | "--immune-tier2-config"
                    | "--models-collection"
                    | "--discord-live-config"
                    | "--room-hearing-config"
                    | "--gaze-reflex-config"
                    | "--periodic-tools-config"
                    | "--rust-kits-dir"
                    | "--rustc-analyzer"
                    | "--rustc-sysroot"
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
        [] => return Ok(bare(Command::Help)),
        ["serve"] => Command::Serve,
        _ => bail!("unknown command; use --help"),
    };
    let excluded_builtins = BuiltinExclusions::try_from(excluded_builtins)
        .context("--exclude-builtins")?;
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
        text("--wemm-voice-yield-quiet")?,
    );
    let zooid_workspace = text("--zooid-workspace")?;
    let zooid_provider = text("--zooid-provider")?;
    let zooids = match (
        zooid_workspace,
        zooid_provider,
        options.remove("--zooid-workdir"),
        options.remove("--local-mind"),
        zooid_mcp_workspaces.is_empty(),
    ) {
        (None, None, None, None, true) => None,
        (Some(workspace), Some(provider), Some(workdir), local_mind, _) => Some(Zooids {
            workspace,
            extra_mcp_workspaces: zooid_mcp_workspaces,
            provider,
            workdir: workdir.into(),
            local_mind: local_mind.map(PathBuf::from),
        }),
        _ => bail!("serve requires all three --zooid-* options to provision placement"),
    };
    if workspace.is_some() || json.is_some() {
        bail!("--workspace and --json apply only to call");
    }
    let wemm = match wemm_raw {
        (None, None, None, None, None, None) => None,
        (Some(models), copy_weights, poll, max_bound, copy_min_free, voice_yield_quiet) => {
            let copy_weights = match copy_weights.as_deref() {
                None | Some("0") | Some("false") => false,
                Some("1") | Some("true") => true,
                Some(other) => {
                    bail!("--wemm-copy-weights must be 0, 1, false, or true; got {other:?}")
                }
            };
            let poll_secs = match poll {
                None => 60u64,
                Some(v) => v
                    .parse::<u64>()
                    .context("--wemm-poll must be a positive integer number of seconds")?,
            };
            let max_bound = match max_bound {
                None => 1usize,
                Some(v) => v
                    .parse::<usize>()
                    .context("--wemm-max-bound must be a positive integer")?,
            };
            let copy_min_free_bytes = match copy_min_free {
                None => None,
                Some(v) => Some(
                    v.parse::<u64>()
                        .context("--wemm-copy-min-free must be a decimal byte count")?,
                ),
            };
            let voice_yield_quiet = match voice_yield_quiet {
                None => erlkonig_core::runtime::DEFAULT_VOICE_YIELD_QUIET,
                Some(v) => std::time::Duration::from_secs(v.parse::<u64>().context(
                    "--wemm-voice-yield-quiet must be a non-negative integer number of seconds",
                )?),
            };
            let cfg = erlkonig_core::runtime::WemmUpkeepConfig {
                models,
                copy_weights,
                copy_min_free_bytes,
                poll_interval: std::time::Duration::from_secs(poll_secs),
                max_bound,
                voice_yield_quiet,
            };
            cfg.validate_basic()?;
            Some(cfg)
        }
        _ => bail!("--wemm-* options require --wemm-models on serve"),
    };
    let tier1_watcher_socket = options.remove("--tier1-watcher-socket").map(PathBuf::from);
    if let Some(path) = &tier1_watcher_socket {
        if !path.is_absolute() {
            bail!("--tier1-watcher-socket must be an absolute path");
        }
    }
    let immune_tier2_config = options.remove("--immune-tier2-config").map(PathBuf::from);
    if let Some(path) = &immune_tier2_config {
        if !path.is_absolute() {
            bail!("--immune-tier2-config must be an absolute path");
        }
    }
    let models_collection = options
        .remove("--models-collection")
        .map(|raw| {
            let s = raw
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("--models-collection must be valid UTF-8"))?;
            erlkonig_core::pile_upgrade::parse_models_collection(s)
        })
        .transpose()?;
    let room_hearing_config = options.remove("--room-hearing-config").map(PathBuf::from);
    if room_hearing_config.as_ref().is_some_and(|p| !p.is_absolute()) { bail!("--room-hearing-config must be an absolute path"); }
    let gaze_reflex_config = options.remove("--gaze-reflex-config").map(PathBuf::from);
    if gaze_reflex_config.as_ref().is_some_and(|p| !p.is_absolute()) { bail!("--gaze-reflex-config must be an absolute path"); }
    let discord_live_config = options.remove("--discord-live-config").map(PathBuf::from);
    if let Some(path) = &discord_live_config {
        if !path.is_absolute() {
            bail!("--discord-live-config must be an absolute path");
        }
    }
    let periodic_tools_config = options.remove("--periodic-tools-config").map(PathBuf::from);
    if let Some(path) = &periodic_tools_config {
        if !path.is_absolute() {
            bail!("--periodic-tools-config must be an absolute path");
        }
    }
    let rust_kits_dir = options.remove("--rust-kits-dir").map(PathBuf::from);
    if let Some(path) = &rust_kits_dir {
        if !path.is_absolute() {
            bail!("--rust-kits-dir must be an absolute path");
        }
    }
    let rustc_analyzer = match (
        options.remove("--rustc-analyzer").map(PathBuf::from),
        options.remove("--rustc-sysroot").map(PathBuf::from),
    ) {
        (None, None) => None,
        (None, Some(_)) => bail!("--rustc-sysroot requires --rustc-analyzer"),
        (Some(driver), sysroot) => {
            if !driver.is_absolute() {
                bail!("--rustc-analyzer must be an absolute path");
            }
            if let Some(sr) = &sysroot
                && !sr.is_absolute()
            {
                bail!("--rustc-sysroot must be an absolute path");
            }
            Some(erlkonig_core::code_analyze::RustcAnalyzerConfig::new(
                driver, sysroot,
            ))
        }
    };
    if url.is_some() || output_json {
        bail!("serve uses the configured endpoint and prints its actual URL");
    }
    Ok(Args {
        command,
        data_dir,
        zooids,
        wemm,
        tier1_watcher_socket,
        immune_tier2_config,
        models_collection,
        discord_live_config,
        room_hearing_config,
        gaze_reflex_config,
        periodic_tools_config,
        excluded_builtins,
        rust_kits_dir,
        rustc_analyzer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &[&str]) -> Result<Args> {
        parse(text.iter().map(|word| OsString::from(*word)))
    }

    #[test]
    fn serve_excludes_only_known_replaceable_builtins() {
        let parsed = args(&[
            "serve", "--exclude-builtins", "goals_list,goals_add",
            "--exclude-builtins", "habit_add",
        ]).unwrap();
        assert_eq!(
            parsed.excluded_builtins.names().collect::<Vec<_>>(),
            ["goals_list", "goals_add", "habit_add"]
        );
        assert!(args(&["serve"]).unwrap().excluded_builtins.names().next().is_none());
        assert!(args(&["serve", "--exclude-builtins"]).is_err());
        assert!(args(&["tools", "list", "--exclude-builtins", "goals_list"]).is_err());
        for value in [
            "", ",goals_list", "goals_list,", "goals_list,,goals_add", "goals_list, goals_add",
            "goals_list ", "goals list", "goals-*", "goals_list,goals_lsit",
        ] {
            assert!(args(&["serve", "--exclude-builtins", value]).is_err(), "{value:?}");
        }
        for name in [
            "list_workspaces", "config_inspect", "faculty_select", "immune_status",
            "code_analyze_rust", "orient_next", "zooid_spawn", "zooid_despawn",
            "secrets_enter_local", "secrets_fulfil_request_local", "secrets_import_1password_local",
        ] {
            let error = args(&["serve", "--exclude-builtins", name]).err().unwrap();
            assert!(format!("{error:#}").contains("reserved host tool"), "{name}: {error:#}");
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
            assert!(args(&words).is_err(), "{words:?}");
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
        assert_eq!(
            parsed.command,
            Command::Client(ClientArgs {
                command: ClientCommand::Call("knowledge_list".into()),
                data_dir: None,
                credential_file: None,
                url: None,
                workspace: Some("My work".into()),
                json: Some("-".into()),
                output_json: true,
            })
        );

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
        let with_mind = [
            &["serve"][..],
            &options,
            &["--local-mind", "/provision/mini.json"],
        ]
        .concat();
        assert_eq!(
            args(&with_mind).unwrap().zooids.unwrap().local_mind,
            Some(PathBuf::from("/provision/mini.json"))
        );
        let with_extra = [
            &["serve"][..],
            &options,
            &[
                "--zooid-mcp-workspace",
                "work",
                "--zooid-mcp-workspace",
                "work/management",
            ],
        ]
        .concat();
        assert_eq!(
            args(&with_extra).unwrap().zooids.unwrap().extra_mcp_workspaces,
            vec!["work".to_owned(), "work/management".to_owned()]
        );
        assert!(args(&["serve", "--zooid-mcp-workspace", "work"]).is_err());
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
        assert_eq!(
            wemm.voice_yield_quiet,
            erlkonig_core::runtime::DEFAULT_VOICE_YIELD_QUIET
        );
        let parsed_quiet = args(&[
            "serve",
            "--wemm-models",
            "25A3305015AC1B827E7856DE37DBF723/w4a4-vw4a16",
            "--wemm-voice-yield-quiet",
            "0",
        ])
        .unwrap();
        assert_eq!(
            parsed_quiet.wemm.unwrap().voice_yield_quiet,
            std::time::Duration::ZERO
        );
        assert!(args(&["serve", "--wemm-voice-yield-quiet", "10"]).is_err());
        assert!(args(&["serve", "--wemm-copy-weights", "1"]).is_err());
        assert!(args(&["tools", "list", "--wemm-models", "root/profile"]).is_err());

        assert_eq!(
            args(&["serve", "--tier1-watcher-socket", "/run/user/1000/tier1.sock"])
                .unwrap()
                .tier1_watcher_socket,
            Some(PathBuf::from("/run/user/1000/tier1.sock"))
        );
        assert!(args(&["serve", "--tier1-watcher-socket", "relative.sock"]).is_err());
        assert!(args(&["tools", "list", "--tier1-watcher-socket", "/run/tier1.sock"]).is_err());
        assert_eq!(
            args(&["serve", "--immune-tier2-config", "/etc/erlkonig/immune-tier2.json"])
                .unwrap()
                .immune_tier2_config,
            Some(PathBuf::from("/etc/erlkonig/immune-tier2.json"))
        );
        assert!(args(&["serve", "--immune-tier2-config", "relative.json"]).is_err());
        assert!(args(&["tools", "list", "--immune-tier2-config", "/etc/tier2.json"]).is_err());
        assert_eq!(
            args(&["serve", "--discord-live-config", "/etc/erlkonig/discord-live.json"])
                .unwrap()
                .discord_live_config,
            Some(PathBuf::from("/etc/erlkonig/discord-live.json"))
        );
        assert!(args(&["serve", "--discord-live-config", "relative.json"]).is_err());
        assert!(args(&["tools", "list", "--discord-live-config", "/etc/discord.json"]).is_err());
        assert_eq!(
            args(&["serve", "--periodic-tools-config", "/etc/erlkonig/periodic-tools.json"])
                .unwrap()
                .periodic_tools_config,
            Some(PathBuf::from("/etc/erlkonig/periodic-tools.json"))
        );
        assert!(args(&["serve", "--periodic-tools-config", "relative.json"]).is_err());
        let mc_hex = format!("blake3:{}", "ab".repeat(32));
        let parsed_mc = args(&["serve", "--models-collection", &mc_hex])
            .unwrap()
            .models_collection
            .unwrap();
        assert_eq!(parsed_mc.raw, [0xab; 32]);
        assert!(args(&["serve", "--models-collection", &"ab".repeat(32)]).is_err());
        assert!(args(&["serve", "--models-collection", "blake3:abcd"]).is_err());
        assert!(args(&["tools", "list", "--models-collection", &mc_hex]).is_err());
        assert!(args(&["tools", "list", "--periodic-tools-config", "/etc/periodic.json"]).is_err());
        assert_eq!(
            args(&["serve", "--rust-kits-dir", "/opt/erlkonig/rust-kits"])
                .unwrap()
                .rust_kits_dir,
            Some(PathBuf::from("/opt/erlkonig/rust-kits"))
        );
        assert!(args(&["serve", "--rust-kits-dir", "relative-kits"]).is_err());
        assert!(args(&["tools", "list", "--rust-kits-dir", "/opt/erlkonig/rust-kits"]).is_err());
        let parsed_analyzer = args(&[
            "serve",
            "--rustc-analyzer",
            "/opt/erlkonig/graph-rustc-xrate",
            "--rustc-sysroot",
            "/opt/erlkonig/sysroot-1.98.0",
        ])
        .unwrap()
        .rustc_analyzer
        .unwrap();
        assert_eq!(
            parsed_analyzer.driver,
            PathBuf::from("/opt/erlkonig/graph-rustc-xrate")
        );
        assert_eq!(
            parsed_analyzer.sysroot,
            Some(PathBuf::from("/opt/erlkonig/sysroot-1.98.0"))
        );
        assert!(args(&["serve", "--rustc-sysroot", "/opt/sysroot"]).is_err());
        assert!(args(&["serve", "--rustc-analyzer", "relative-bin"]).is_err());
        assert!(args(&[
            "serve",
            "--rustc-analyzer",
            "/opt/bin",
            "--rustc-sysroot",
            "relative-sysroot"
        ])
        .is_err());
    }
}
