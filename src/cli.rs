use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};

/// Define the available output formats
#[derive(ValueEnum, Clone, Debug)]
pub enum OutputFormat {
    Text,
    Json,
    Yaml,
    Csv,
}

#[derive(ValueEnum, Clone, Debug)]
pub enum OutputStyle {
    Rounded,
    Blank,
    Markdown,
}

fn parse_kv_option(raw: &str) -> Result<(String, String), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("expected KEY[=VALUE]".to_string());
    }
    let (raw_key, value_part) = match trimmed.split_once('=') {
        Some((key, value)) => (key, Some(value)),
        None => (trimmed, None),
    };
    let key = raw_key.trim_start_matches('-').trim();
    if key.is_empty() {
        return Err("option name cannot be empty".to_string());
    }
    let value = value_part
        .map(|v| v.trim().to_string())
        .unwrap_or_else(|| "".to_string());
    Ok((key.to_string(), value))
}

#[derive(Parser)]
#[command(name = "check_nsclient")]
#[command(author)]
#[command(version)]
#[command(about = "NSClient command line client", long_about = None)]
pub struct Cli {
    /// Print debug information (HTTP requests/responses) to stderr; repeat for more detail
    #[arg(short, long, action = clap::ArgAction::Count)]
    pub(crate) debug: u8,

    /// Show more information
    #[arg(long, value_enum)]
    pub output_long: bool,

    /// Set the output style (if format is text)
    #[arg(long, value_enum, default_value_t = OutputStyle::Rounded)]
    pub output_style: OutputStyle,

    /// Set the output format: text (the default), json, yaml or csv
    #[arg(long, value_enum, global = true)]
    pub output: Option<OutputFormat>,

    /// Output JSON (same as --output json)
    #[arg(long, global = true, conflicts_with_all = ["output", "yaml", "csv"])]
    pub json: bool,

    /// Output YAML (same as --output yaml)
    #[arg(long, global = true, conflicts_with_all = ["output", "json", "csv"])]
    pub yaml: bool,

    /// Output CSV (same as --output csv)
    #[arg(long, global = true, conflicts_with_all = ["output", "json", "yaml"])]
    pub csv: bool,

    /// Use WSL workarounds for keyring (token storage)
    #[arg(long)]
    pub(crate) wsl: bool,

    #[command(subcommand)]
    pub(crate) command: Commands,
}

impl Cli {
    /// The output format asked for, with `--json`, `--yaml` and `--csv` read as
    /// the `--output` they stand for; text when none is given.
    ///
    /// clap refuses two of them on the same level, but these are global, and
    /// one before `nsclient` and another after it reach here both set.
    pub fn output_format(&self) -> anyhow::Result<OutputFormat> {
        let given: Vec<OutputFormat> = [
            self.output.clone(),
            self.json.then_some(OutputFormat::Json),
            self.yaml.then_some(OutputFormat::Yaml),
            self.csv.then_some(OutputFormat::Csv),
        ]
        .into_iter()
        .flatten()
        .collect();
        match given.as_slice() {
            [] => Ok(OutputFormat::Text),
            [format] => Ok(format.clone()),
            _ => anyhow::bail!("Only one of --output, --json, --yaml and --csv can be given"),
        }
    }
}

#[derive(Subcommand)]
pub enum NSClientCommands {
    /// Send a ping to ensure NSClient++ can be reached
    Ping {},
    /// Show version
    Version {},
    /// Manage modules
    Modules {
        #[command(subcommand)]
        command: ModulesCommand,
    },
    /// Execute and show checks (`queries` still works as an alias)
    #[command(alias = "queries")]
    Checks {
        #[command(subcommand)]
        command: ChecksCommand,
    },
    /// List query aliases
    Aliases {
        #[command(subcommand)]
        command: AliasesCommand,
    },
    /// Inspect the event store
    Events {
        #[command(subcommand)]
        command: EventsCommand,
    },
    /// Show the agent tags
    Tags {
        #[command(subcommand)]
        command: TagsCommand,
    },
    /// Inspect and refresh the host inventory
    Facts {
        #[command(subcommand)]
        command: FactsCommand,
    },
    /// Discover what this agent can check and submit to
    Metadata {
        #[command(subcommand)]
        command: MetadataCommand,
    },
    /// Inspect/acknowledge logs
    Logs {
        #[command(subcommand)]
        command: LogsCommand,
    },
    /// Manage scripts
    Scripts {
        #[command(subcommand)]
        command: ScriptsCommand,
    },
    /// Inspect settings
    Settings {
        #[command(subcommand)]
        command: SettingsCommand,
    },
    /// Metrics & health surfaces
    Metrics {
        #[command(subcommand)]
        command: MetricsCommand,
    },
    /// Auth / session helpers
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Inspect the log of failed checks, and what the host looked like when they failed
    Failures {
        #[command(subcommand)]
        command: FailuresCommand,
    },
    /// Poll the passive result cache (and feed it into Nagios)
    Results {
        #[command(subcommand)]
        command: ResultsCommand,
    },
    /// Legacy command (same as client)
    Test {},
    /// Connect to and interact with NSClient
    Client {},
}
#[derive(Args)]
pub struct NSClientCommandOptions {
    /// The timeout in seconds
    #[arg(short, long, default_value_t = 30)]
    pub(crate) timeout_s: u64,
    /// The user agent to use
    #[arg(short = 'A', long, default_value = "nscp-client")]
    pub(crate) user_agent: String,
    /// The profile to connect to
    #[arg(short = 'p', long)]
    pub(crate) profile: Option<String>,
    /// The subcommand to run
    #[command(subcommand)]
    pub(crate) command: NSClientCommands,
}

#[derive(Subcommand)]
pub enum ProfileCommands {
    /// List all profiles
    List {},
    /// Show details about a profile
    Show { id: String },
    /// Set the default profile
    SetDefault { id: String },
    /// Remove a profile
    Remove { id: String },
}

/// NRPE protocol version to speak
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum NrpeProtocolVersion {
    /// Fixed size packets; understood by every NRPE server
    #[value(name = "2")]
    V2,
    /// Variable size packets, for queries and answers beyond the payload length
    #[value(name = "4")]
    V4,
}

#[derive(Subcommand)]
pub enum NrpeCommand {
    /// Check that the NRPE server answers (does not run a check)
    Ping {},
    /// Run a check (Nagios compatible output and exit code)
    #[command(trailing_var_arg = true)]
    Query {
        /// The command to run, as the server knows it
        command: String,
        /// Arguments for the command (the server has to allow arguments)
        #[arg(allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Args)]
pub struct NrpeCommandOptions {
    /// The host to connect to
    #[arg(short = 'H', long)]
    pub(crate) host: String,
    /// The port the NRPE server listens on
    #[arg(short, long, default_value_t = 5666)]
    pub(crate) port: u16,
    /// The timeout in seconds, for the whole exchange
    #[arg(short, long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..))]
    pub(crate) timeout_s: u64,
    /// The NRPE protocol version to speak
    #[arg(long, value_enum, default_value_t = NrpeProtocolVersion::V2)]
    pub(crate) protocol_version: NrpeProtocolVersion,
    /// Payload length of a version 2 packet; has to match the server's `payload length`
    #[arg(
        long,
        default_value_t = crate::nrpe::DEFAULT_PAYLOAD_LENGTH,
        value_parser = parse_payload_length
    )]
    pub(crate) payload_length: usize,
    /// Connect without TLS (for servers that have it turned off)
    #[arg(
        long,
        conflicts_with_all = ["insecure", "ca", "server_name", "certificate", "certificate_key"]
    )]
    pub(crate) no_tls: bool,
    /// Do not verify the server certificate
    // Trusting a CA and trusting everybody are two different requests; taking
    // both would mean quietly dropping one of them.
    #[arg(short = 'k', long, conflicts_with = "ca")]
    pub(crate) insecure: bool,
    /// CA certificate(s) to trust besides the system's (PEM)
    #[arg(long, value_name = "FILE")]
    pub(crate) ca: Option<String>,
    /// Name the server certificate must be valid for, if not the host connected to
    #[arg(long, value_name = "NAME")]
    pub(crate) server_name: Option<String>,
    /// Client certificate to present (PEM), for servers that verify their clients
    #[arg(long, value_name = "FILE", requires = "certificate_key")]
    pub(crate) certificate: Option<String>,
    /// Private key of the client certificate (PEM)
    #[arg(long, value_name = "FILE", requires = "certificate")]
    pub(crate) certificate_key: Option<String>,
    /// The subcommand to run
    #[command(subcommand)]
    pub(crate) command: NrpeCommand,
}

/// Was the `nrpe` command asked for? Answered from the raw arguments, because
/// it is needed exactly when parsing them failed: a usage error of `nrpe` has
/// to end the way a Nagios plugin ends, not the way clap ends.
pub fn is_nrpe_invocation(args: impl IntoIterator<Item = String>) -> bool {
    use clap::CommandFactory;
    let cli = Cli::command();
    // Does the top level option matching `found` consume the next argument?
    let takes_value = |found: &dyn Fn(&clap::Arg) -> bool| {
        cli.get_arguments()
            .any(|arg| found(arg) && arg.get_action().takes_values())
    };
    let mut args = args.into_iter();
    // The sub command is the first argument that is neither an option nor the
    // value of one.
    while let Some(arg) = args.next() {
        if arg == "--" {
            return args.next().as_deref() == Some("nrpe");
        } else if let Some(long) = arg.strip_prefix("--") {
            if !long.contains('=') && takes_value(&|a| a.get_long() == Some(long)) {
                args.next();
            }
        } else if let Some(shorts) = arg.strip_prefix('-').filter(|s| !s.is_empty()) {
            // In a cluster such as `-dd` only the last flag can take a value
            // from the next argument.
            let last = shorts.chars().last();
            if takes_value(&|a| a.get_short() == last) {
                args.next();
            }
        } else {
            return arg == "nrpe";
        }
    }
    false
}

fn parse_payload_length(raw: &str) -> Result<usize, String> {
    use crate::nrpe::{MAX_PAYLOAD_LENGTH, MIN_PAYLOAD_LENGTH};
    match raw.parse::<usize>() {
        Ok(length) if (MIN_PAYLOAD_LENGTH..=MAX_PAYLOAD_LENGTH).contains(&length) => Ok(length),
        _ => Err(format!(
            "expected a number of bytes between {MIN_PAYLOAD_LENGTH} and {MAX_PAYLOAD_LENGTH}"
        )),
    }
}

// Parsed once per process, so the size of the largest sub command does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
pub enum Commands {
    /// Communicate with NSClient
    #[command(name = "nsclient")]
    NSClient(NSClientCommandOptions),
    /// Run checks over NRPE (the check_nrpe protocol)
    Nrpe(NrpeCommandOptions),
    /// Show version
    Version {},
    /// Manage profiles
    Profile {
        #[command(subcommand)]
        command: ProfileCommands,
    },
    /// Communicate with an NSClient++ fleet server
    Fleet(FleetCommandOptions),
    /// Manage the language models that explain failed checks (`checks execute-nagios --llm`)
    Llm {
        #[command(subcommand)]
        command: LlmCommands,
    },
}

#[derive(Subcommand)]
pub enum LlmCommands {
    /// Store a language model to explain failed checks with
    ///
    /// The first one stored becomes the default; pick another with `--llm ID` on
    /// `checks execute-with-context`. The API key is prompted for unless --api-key is given,
    /// and kept in the system keyring. Examples:
    ///
    ///   check_nsclient llm login claude --provider anthropic
    ///   check_nsclient llm login chatgpt --provider openai --model gpt-4o-mini
    ///   check_nsclient llm login local --provider ollama --model llama3.1 --url http://10.0.0.5:11434
    Login {
        /// Profile ID to store the model under
        #[arg(default_value = "default")]
        id: String,
        /// anthropic (Claude), openai (ChatGPT, or anything that speaks its API) or ollama
        #[arg(long)]
        provider: String,
        /// The model; the provider's default when omitted (claude-haiku-5-5, gpt-4o-mini, llama3.1)
        #[arg(long)]
        model: Option<String>,
        /// The provider's base URL, for an OpenAI-compatible gateway or an Ollama on another host
        #[arg(long)]
        url: Option<String>,
        /// API key. Prompted for when omitted (except for ollama), so it stays out of shell history
        #[arg(long)]
        api_key: Option<String>,
        /// Ask the model at most N times a day (UTC) with this profile, to cap the cost.
        /// Once used up, checks are printed without an explanation until 00:00 UTC.
        /// No limit when omitted
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
        daily_limit: Option<u32>,
    },
    /// Remove a stored language model and its API key
    Logout {
        /// Profile ID to remove
        #[arg(default_value = "default")]
        id: String,
    },
    /// List the stored language models
    List {},
}

#[derive(Args)]
pub struct FleetCommandOptions {
    /// The timeout in seconds. Explaining an error waits on a language model, which can take
    /// tens of seconds.
    #[arg(short, long, default_value_t = 120)]
    pub(crate) timeout_s: u64,
    /// The fleet profile to use (see `fleet login`); the default profile when omitted
    #[arg(short = 'p', long)]
    pub(crate) profile: Option<String>,
    /// Fleet server URL, instead of the profile's
    #[arg(long, env = "FLEET_URL")]
    pub(crate) url: Option<String>,
    /// Fleet API key (nsk_…), instead of the profile's
    #[arg(long, env = "FLEET_API_KEY", hide_env_values = true)]
    pub(crate) api_key: Option<String>,
    /// The subcommand to run
    #[command(subcommand)]
    pub(crate) command: FleetCommands,
}

#[derive(Subcommand)]
pub enum FleetCommands {
    /// Store a fleet server URL and API key as a profile
    Login {
        /// Profile ID to store the credentials under
        #[arg(default_value = "default")]
        id: String,
        /// Fleet server URL, for example https://fleet.example.com
        #[arg(long)]
        url: String,
        /// API key (nsk_…). Prompted for when omitted, so it stays out of shell history
        #[arg(long)]
        api_key: Option<String>,
        /// Allow insecure TLS connections
        #[arg(long)]
        insecure: bool,
        /// Root CA certificate (PEM) to trust in addition to the system roots
        #[arg(long)]
        ca: Option<String>,
    },
    /// Remove a stored fleet profile and its API key
    Logout {
        /// Profile ID to remove
        #[arg(default_value = "default")]
        id: String,
    },
    /// Explain an error from your monitoring system using the host's latest snapshot and facts
    ///
    /// The error is the remaining arguments, joined by spaces, or standard input when none
    /// are given (or the only one is `-`). For example, from a Nagios notification command:
    ///
    ///   check_nsclient fleet explain --host "$HOSTNAME$" --check "$SERVICEDESC$" "$SERVICEOUTPUT$"
    #[command(trailing_var_arg = true)]
    Explain {
        /// The host the error is about: its hostname as the fleet knows it, or its id
        #[arg(long)]
        host: String,
        /// The check the error is about: a command (check_drivesize) or an alias (disk_c).
        /// Without it, a check named in the error is used if there is one
        #[arg(long)]
        check: Option<String>,
        /// The error text
        #[arg(allow_hyphen_values = true)]
        error: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum ModulesCommand {
    /// List modules
    List {
        /// List all modules (not just loaded modules)
        #[arg(short, long)]
        all: bool,
        /// Show all information (same as --output-long)
        #[arg(short, long)]
        long: bool,
    },
    /// Show details about a module
    Show { id: String },
    /// Load a module so it can be used.
    Load { id: String },
    /// Unload a module so it cannot be used.
    Unload { id: String },
    /// Enable a module so it will be loaded on startup.
    Enable { id: String },
    /// Disable a module so it will no longer be loaded on startup.
    Disable { id: String },
    /// Load and enable a module so it can be used.
    Use { id: String },
    /// Upload a module archive and load it.
    ///
    /// The archive is stored as <module-path>/<ID>.zip on the server and loaded
    /// immediately, so its code runs as the user the service runs as. Only
    /// upload archives you trust.
    Upload {
        /// Name to store the module under
        id: String,
        /// Module archive (.zip) to upload
        #[arg(long)]
        file: String,
    },
}

/// The "which agent" part of the help for the commands that run a check.
///
/// The agent is not an option of the check: it is the profile, chosen on
/// `nsclient` before `checks`, which people miss when they look for a `--host`.
macro_rules! connect_help {
    ($example:literal) => {
        concat!(
            "Connecting:\n",
            "  The agent the check runs on comes from a profile, not from this command.\n",
            "  Store an agent's URL and credentials once (the first profile becomes the default):\n",
            "\n",
            "    check_nsclient nsclient auth login web01 --url https://web01.example.com:8443 --username admin\n",
            "\n",
            "  Then pick it with -p/--profile on `nsclient`, before `checks`:\n",
            "\n",
            "    check_nsclient nsclient -p web01 checks ",
            $example,
            "\n",
            "\n",
            "  Without -p the default profile is used (change it with `check_nsclient profile set-default`).",
        )
    };
}

#[derive(Subcommand)]
pub enum ChecksCommand {
    /// List checks
    List {
        /// Show all information (same as --output-long)
        #[arg(short, long)]
        long: bool,
    },
    /// Show details about a query
    Show { id: String },
    /// Show what a query accepts: its options and its filter keywords
    // Named `describe` rather than `help` (which the REST endpoint is called):
    // clap reserves `help` for printing a command's own usage, and registering
    // it here is a hard error at startup.
    Describe {
        id: String,
        /// Show the full descriptions rather than the summary line
        #[arg(short, long)]
        long: bool,
    },
    /// Execute a query (show output)
    ///
    /// With --context-file or --llm, a check that does not come back OK is
    /// also looked up in the agent's failed-check log (see `checks
    /// execute-with-context`). Options go before the check name.
    #[command(trailing_var_arg = true, after_help = connect_help!("execute check_cpu \"warning=load > 80\""))]
    Execute {
        #[command(flatten)]
        failure: FailureArgs,
        /// The check to run: a command such as check_cpu, or an alias
        id: String,
        /// Arguments to pass to the query (use KEY=VALUE, --KEY=VALUE or bare KEY for boolean flags)
        #[arg(value_name = "KEY=VALUE", value_parser = parse_kv_option, allow_hyphen_values = true)]
        args: Vec<(String, String)>,
    },
    /// Execute a query (Nagios compatible output)
    ///
    /// The exit code is the check's (0-3). With --context-file or --llm, a
    /// check that does not come back OK is also looked up in the agent's
    /// failed-check log (see `checks execute-with-context`); the exit code
    /// stays the check's either way. Options go before the check name:
    ///
    ///   check_nsclient nsclient -p web01 checks execute-nagios --context-file /tmp/ctx.json check_cpu
    ///
    ///   check_nsclient nsclient -p web01 checks execute-nagios --llm check_cpu
    ///
    ///   check_nsclient nsclient -p web01 checks execute-nagios --llm=local check_cpu
    #[command(trailing_var_arg = true, after_help = connect_help!("execute-nagios check_cpu \"warning=load > 80\""))]
    ExecuteNagios {
        #[command(flatten)]
        failure: FailureArgs,
        /// The check to run: a command such as check_cpu, or an alias
        id: String,
        /// Additional query options (use KEY=VALUE or --KEY=VALUE, values keep order specified)
        #[arg(value_name = "KEY=VALUE", value_parser = parse_kv_option, allow_hyphen_values = true)]
        args: Vec<(String, String)>,
    },
    /// Execute a query (Nagios compatible exit code) and, if it fails, print the
    /// metrics and diagnostics the agent recorded with the failure
    ///
    /// The check is printed as execute-nagios prints it, followed by the
    /// failure, the metrics and the diagnostics at the time as tables; --json
    /// or --yaml print the check and its context as one document instead. The
    /// exit code is the check's.
    ///
    /// To keep the context in a file instead, use `execute-nagios
    /// --context-file FILE`; to have a language model explain the failure, use
    /// `execute-nagios --llm`.
    ///
    /// Needs `failures.list` on the agent, and `capture metrics` / `capture
    /// diagnostics` under [/settings/core/failed checks] for the context to hold
    /// anything.
    #[command(
        trailing_var_arg = true,
        after_help = connect_help!("execute-with-context check_cpu")
    )]
    ExecuteWithContext {
        /// The check to run: a command such as check_cpu, or an alias
        id: String,
        /// Additional query options (use KEY=VALUE or --KEY=VALUE, values keep order specified)
        #[arg(value_name = "KEY=VALUE", value_parser = parse_kv_option, allow_hyphen_values = true)]
        args: Vec<(String, String)>,
    },
}

/// What `execute` and `execute-nagios` do with a check that does not come back OK.
#[derive(Args, Clone, Debug, Default, PartialEq)]
pub struct FailureArgs {
    /// When the check fails, write it with the failure context the agent recorded
    /// (JSON) to this file
    #[arg(long, alias = "context", value_name = "FILE")]
    pub context_file: Option<String>,
    /// When the check fails, have a language model explain it, below the check's
    /// own output. Bare --llm uses the default LLM profile, --llm=ID another one
    /// (see `check_nsclient llm login`); LLM_PROVIDER, LLM_MODEL, LLM_BASE_URL and
    /// LLM_API_KEY override it field by field
    #[arg(
        long,
        value_name = "ID",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = ""
    )]
    pub llm: Option<String>,
}

impl FailureArgs {
    /// The LLM profile `--llm` names: `None` inside for the default one, `None` outside
    /// when no explanation was asked for.
    pub fn llm_profile(&self) -> Option<Option<&str>> {
        self.llm
            .as_deref()
            .map(|id| Some(id).filter(|id| !id.is_empty()))
    }
}

#[derive(Subcommand)]
pub enum AliasesCommand {
    /// List aliases
    List {
        /// Show all information (same as --output-long)
        #[arg(short, long)]
        long: bool,
    },
}

#[derive(Subcommand)]
pub enum MetadataCommand {
    /// List the available metadata resources
    List {},
    /// List the performance counters this host exposes (Windows)
    Counters {},
    /// List the registered submission channels and their modules
    Channels {},
}

#[derive(Subcommand)]
pub enum TagsCommand {
    /// Show all tags set on this agent
    Show {},
}

#[derive(Subcommand)]
pub enum FactsCommand {
    /// Show the collected inventory, or a subtree (does not trigger collection)
    Show {
        /// Dotted fact path, for example os, os.family or storage.volumes
        path: Option<String>,
        /// Show full values and errors instead of truncating them (same as --output-long)
        #[arg(short, long)]
        long: bool,
    },
    /// Ask all enabled producers to collect now and show the resulting inventory
    Refresh {
        /// Show full values and errors instead of truncating them (same as --output-long)
        #[arg(short, long)]
        long: bool,
    },
}

#[derive(Subcommand)]
pub enum EventsCommand {
    /// List buffered events
    List {},
    /// Drain the event store (shows the events that were removed)
    Clear {},
}

#[derive(Subcommand)]
pub enum LogsCommand {
    /// List log records (paginated)
    List {
        /// Page number (starts at 1)
        #[arg(long, default_value_t = 1u64)]
        page: u64,
        /// Page size
        #[arg(long, default_value_t = 50u64)]
        size: u64,
        /// Filter by level (INFO/WARNING/ERROR/...)
        #[arg(long)]
        level: Option<String>,
        /// Show file/line columns
        #[arg(short, long)]
        long: bool,
    },
    /// Show current log counter status
    Status {},
    /// Reset aggregated log status counters
    Reset {},
    /// Drop every buffered log record
    Clear {},
    /// Append a record to the agent log
    Add {
        /// Message to log
        #[arg(long)]
        message: String,
        /// Level to log at (debug/info/warning/error)
        #[arg(long, default_value = "info")]
        level: String,
        /// File to attribute the record to
        #[arg(long, default_value = "check_nsclient")]
        file: String,
        /// Line to attribute the record to
        #[arg(long, default_value_t = 0)]
        line: u64,
    },
}

#[derive(Subcommand)]
pub enum ScriptsCommand {
    /// List the available script runtimes
    ListRuntimes {},
    /// List the scripts of a runtime
    List {
        #[arg(long)]
        runtime: String,
        /// List every script file, not just the ones wired up as a command
        #[arg(short, long)]
        all: bool,
    },
    /// Show a script definition (or the script itself)
    Show {
        /// Runtime the script belongs to (ext, lua, py)
        #[arg(long)]
        runtime: String,
        /// Name of the script (or a path such as scripts/check_x.sh)
        script: String,
    },
    /// Upload a script, replacing any existing definition
    Add {
        /// Runtime to add the script to (ext, lua, py)
        #[arg(long)]
        runtime: String,
        /// Name to store the script under
        script: String,
        /// File to read the script from
        #[arg(long)]
        file: String,
    },
    /// Delete a script definition (or the script file)
    Delete {
        /// Runtime the script belongs to (ext, lua, py)
        #[arg(long)]
        runtime: String,
        /// Name of the script (or a path such as scripts/check_x.sh)
        script: String,
    },
}

#[derive(Subcommand)]
pub enum SettingsCommand {
    /// Summary if settings are dirty
    Status {},
    /// List settings entries
    List {
        /// Only list keys under this path (default: the whole store)
        #[arg(long, default_value = "")]
        path: String,
    },
    /// Show setting descriptions
    Descriptions {
        /// Only describe keys under this path (default: everything)
        #[arg(long, default_value = "")]
        path: String,
        /// Include sample keys
        #[arg(long)]
        samples: bool,
        /// Show all information (same as --output-long)
        #[arg(short, long)]
        long: bool,
    },
    /// Update a setting value
    Set {
        /// Path of the setting (section)
        #[arg(long)]
        path: String,
        /// Key of the setting
        #[arg(long)]
        key: String,
        /// New value
        #[arg(long)]
        value: String,
    },
    /// Show the changes made since the last save
    Diff {
        /// Only show changes under this path
        #[arg(long, default_value = "")]
        path: String,
    },
    /// Remove a setting key, or a whole section
    // Removing a whole section is destructive, so it has to be asked for
    // explicitly rather than by leaving --key out.
    #[command(group = ArgGroup::new("target").required(true).args(["key", "all_keys"]))]
    Delete {
        /// Path of the setting (section)
        #[arg(long)]
        path: String,
        /// Key to remove
        #[arg(long)]
        key: Option<String>,
        /// Remove every key under the path instead of a single key
        #[arg(long)]
        all_keys: bool,
    },
    /// Issue settings command (load/save/reload)
    Command {
        #[arg(value_enum)]
        action: SettingsCommandActionCli,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum SettingsCommandActionCli {
    Load,
    Save,
    Reload,
}

#[derive(Subcommand)]
pub enum MetricsCommand {
    /// Show all metrics as a table (or json/yaml/csv)
    Show {
        /// Also report what each metric means -- its unit, type, help text and
        /// labels -- read from the same snapshot as the values
        #[arg(short, long)]
        meta: bool,
        /// Show the labels and help text too (only the described listing has
        /// columns to reveal, so this needs --meta)
        #[arg(short, long, requires = "meta")]
        long: bool,
    },
    /// Dump metrics in the OpenMetrics/Prometheus text exposition format
    Openmetrics {},
}

#[derive(Subcommand)]
pub enum FailuresCommand {
    /// List the checks that recently came back WARNING, CRITICAL or UNKNOWN (newest first)
    List {
        /// Comma-separated list of ok, warning, critical, unknown (or 0-3)
        #[arg(long)]
        status: Option<String>,
        /// Only failures of this command or alias (case-insensitive)
        #[arg(long)]
        command: Option<String>,
        /// Only failures recorded after this index (for polling)
        #[arg(long, value_name = "INDEX")]
        since: Option<u64>,
        /// At most this many failures, after the other filters
        #[arg(long)]
        limit: Option<u64>,
        /// Show all information (same as --output-long)
        #[arg(short, long)]
        long: bool,
    },
    /// Show how the failed-check log is configured on the agent
    Status {},
    /// Show the metrics and diagnostics a failed check was recorded with
    Context {
        /// The index of the failure (from `failures list`)
        index: u64,
        /// Only show this part: `metrics`, or the name of a diagnostics
        /// section (e.g. processes.top_cpu). Text shows every part unless this
        /// is given; csv, which can only hold one table, defaults to metrics
        #[arg(long)]
        section: Option<String>,
        /// Show the labels and help text of the metrics too
        #[arg(short, long)]
        long: bool,
    },
    /// Empty the failed-check log
    Clear {},
}

/// Server side filter for the result cache (all optional, combined with AND).
#[derive(Args, Clone, Debug, Default)]
pub struct ResultFilterArgs {
    /// Only results that arrived on this channel
    #[arg(long)]
    pub channel: Option<String>,
    /// Only results submitted by this host (as the agent named it)
    #[arg(long)]
    pub host: Option<String>,
    /// Only results for this command
    #[arg(long)]
    pub command: Option<String>,
    /// Only results submitted under this alias
    #[arg(long)]
    pub alias: Option<String>,
    /// Comma-separated list of ok, warning, critical, unknown (or 0-3)
    #[arg(long)]
    pub status: Option<String>,
}

/// Where `results feed` delivers the passive results.
#[derive(Args, Clone, Debug, Default)]
#[group(required = true, multiple = false)]
pub struct FeedTargetArgs {
    /// Append PROCESS_SERVICE_CHECK_RESULT lines to the Nagios command file
    /// (e.g. /usr/local/nagios/var/rw/nagios.cmd)
    #[arg(long, value_name = "FILE")]
    pub command_file: Option<String>,
    /// Drop a check result file into the Nagios check_result_path spool directory
    /// (e.g. /usr/local/nagios/var/spool/checkresults)
    #[arg(long, value_name = "DIR")]
    pub spool_dir: Option<String>,
    /// Print the PROCESS_SERVICE_CHECK_RESULT lines instead of delivering them
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Subcommand)]
pub enum ResultsCommand {
    /// List (and, unless the server has `clear on poll = false`, drain) cached results
    List {
        #[command(flatten)]
        filter: ResultFilterArgs,
        /// Show all information (same as --output-long)
        #[arg(short, long)]
        long: bool,
    },
    /// Show one cached result (never drains it)
    Show {
        /// The cache key, e.g. srv1/check_cpu
        key: String,
    },
    /// Drop one cached result
    Delete {
        /// The cache key, e.g. srv1/check_cpu
        key: String,
    },
    /// Empty the result cache
    Clear {},
    /// Poll the cache and submit every result to Nagios as a passive check.
    ///
    /// Runs as a single active check: each cached result becomes one
    /// PROCESS_SERVICE_CHECK_RESULT for the service named by --service, the
    /// plugin output summarises what was fed and the exit code is OK unless
    /// the feed itself failed (or --worst is given).
    Feed {
        #[command(flatten)]
        target: FeedTargetArgs,
        #[command(flatten)]
        filter: ResultFilterArgs,
        /// Nagios host_name to submit the results under (default: the host
        /// the agent reported, pass $HOSTNAME$ from the Nagios command)
        #[arg(long, value_name = "HOST")]
        nagios_host: Option<String>,
        /// Service description template; variables: ${alias-or-command},
        /// ${alias}, ${command}, ${host}, ${source}, ${channel}, ${key}
        #[arg(long, default_value = "${alias-or-command}", value_name = "TEMPLATE")]
        service: String,
        /// Submit results older than this many seconds as UNKNOWN (0 = never)
        #[arg(long, default_value_t = 0, value_name = "SECONDS")]
        max_age: i64,
        /// Exit with the worst state of the fed results instead of OK
        #[arg(long)]
        worst: bool,
    },
}

#[derive(Subcommand)]
pub enum AuthCommand {
    /// Login and store token
    Login {
        /// Profile ID to store the token under
        #[arg(default_value = "default")]
        id: String,
        /// NSClient++ URL
        #[arg(long, default_value = "https://localhost:8443")]
        url: String,
        /// Username to login with
        #[arg(long, default_value = "admin")]
        username: String,
        /// Password to login with (prompted for when omitted; prefer the environment
        /// variable or the prompt over the flag to keep it out of the shell history)
        #[arg(long, env = "CHECK_NSCLIENT_PASSWORD", hide_env_values = true)]
        password: Option<String>,
        /// Allow insecure TLS connections (i.e. dont validate certificate)
        #[arg(long)]
        insecure: bool,
        /// CA File to use for TLS connections
        #[arg(long)]
        ca: Option<String>,
    },
    /// Logout and forget stored token
    Logout { id: String },
    /// Show who the stored credentials authenticate as
    Status {},
    /// Refresh the api key (using the stored password)
    Refresh {
        /// Profile ID of profile to refresh token
        #[arg(default_value = "default")]
        id: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("check_nsclient").chain(args.iter().copied()))
            .unwrap_or_else(|e| panic!("failed to parse {args:?}: {e}"))
    }

    fn query_args(cli: &Cli) -> (&str, &[(String, String)]) {
        match &cli.command {
            Commands::NSClient(opts) => match &opts.command {
                NSClientCommands::Checks {
                    command: ChecksCommand::Execute { id, args, .. },
                } => (id, args),
                NSClientCommands::Checks {
                    command: ChecksCommand::ExecuteNagios { id, args, .. },
                } => (id, args),
                _ => panic!("not a query execute command"),
            },
            _ => panic!("not an nsclient command"),
        }
    }

    #[test]
    fn execute_accepts_hyphenated_key_value_arguments() {
        let cli = parse(&[
            "nsclient",
            "queries", // the old name, kept as an alias of `checks`
            "execute",
            "check_cpu",
            "--warning=load>80",
            "-c",
            "time=5m",
            "show-all",
        ]);
        let (id, args) = query_args(&cli);
        assert_eq!(id, "check_cpu");
        assert_eq!(
            args,
            &[
                ("warning".to_string(), "load>80".to_string()),
                ("c".to_string(), String::new()),
                ("time".to_string(), "5m".to_string()),
                ("show-all".to_string(), String::new()),
            ]
        );
    }

    #[test]
    fn execute_nagios_accepts_hyphenated_key_value_arguments() {
        let cli = parse(&[
            "nsclient",
            "checks",
            "execute-nagios",
            "check_memory",
            "--critical=used>90%",
        ]);
        let (id, args) = query_args(&cli);
        assert_eq!(id, "check_memory");
        assert_eq!(args, &[("critical".to_string(), "used>90%".to_string())]);
    }

    fn failure_args(cli: &Cli) -> FailureArgs {
        match &cli.command {
            Commands::NSClient(NSClientCommandOptions {
                command:
                    NSClientCommands::Checks {
                        command:
                            ChecksCommand::Execute { failure, .. }
                            | ChecksCommand::ExecuteNagios { failure, .. },
                    },
                ..
            }) => failure.clone(),
            _ => panic!("not execute or execute-nagios"),
        }
    }

    #[test]
    fn execute_takes_a_context_file_and_a_model_before_the_check() {
        for command in ["execute", "execute-nagios"] {
            let cli = parse(&[
                "nsclient",
                "checks",
                command,
                "--context-file",
                "ctx.json",
                "--llm=claude",
                "check_cpu",
                "--warning=load>80",
            ]);
            let failure = failure_args(&cli);
            assert_eq!(failure.context_file.as_deref(), Some("ctx.json"));
            assert_eq!(failure.llm_profile(), Some(Some("claude")));
            let (id, args) = query_args(&cli);
            assert_eq!(id, "check_cpu");
            assert_eq!(args, &[("warning".to_string(), "load>80".to_string())]);
        }
    }

    #[test]
    fn a_bare_llm_uses_the_default_profile_and_leaves_the_check_name_alone() {
        let cli = parse(&[
            "nsclient",
            "checks",
            "execute-nagios",
            "--llm",
            "--context",
            "ctx.json",
            "check_cpu",
        ]);
        let failure = failure_args(&cli);
        assert_eq!(failure.llm_profile(), Some(None));
        assert_eq!(failure.context_file.as_deref(), Some("ctx.json"));

        let cli = parse(&["nsclient", "checks", "execute-nagios", "--llm", "check_cpu"]);
        assert_eq!(failure_args(&cli).llm_profile(), Some(None));
        assert_eq!(query_args(&cli).0, "check_cpu");

        let cli = parse(&["nsclient", "checks", "execute", "check_cpu"]);
        assert_eq!(failure_args(&cli), FailureArgs::default());
    }

    #[test]
    fn execute_with_context_takes_the_check_and_its_arguments() {
        let cli = parse(&[
            "nsclient",
            "checks",
            "execute-with-context",
            "check_cpu",
            "--warning=load>80",
        ]);
        let Commands::NSClient(NSClientCommandOptions {
            command:
                NSClientCommands::Checks {
                    command: ChecksCommand::ExecuteWithContext { id, args },
                },
            ..
        }) = cli.command
        else {
            panic!("not execute-with-context");
        };
        assert_eq!(id, "check_cpu");
        assert_eq!(args, vec![("warning".to_string(), "load>80".to_string())]);
    }

    #[test]
    fn llm_login_takes_a_daily_limit_of_at_least_one() {
        let cli = parse(&[
            "llm",
            "login",
            "claude",
            "--provider",
            "anthropic",
            "--daily-limit",
            "50",
        ]);
        let Commands::Llm {
            command: LlmCommands::Login { daily_limit, .. },
        } = cli.command
        else {
            panic!("not llm login");
        };
        assert_eq!(daily_limit, Some(50));
        for bad in ["0", "-1", "lots"] {
            assert!(
                Cli::try_parse_from([
                    "check_nsclient",
                    "llm",
                    "login",
                    "--provider",
                    "anthropic",
                    "--daily-limit",
                    bad,
                ])
                .is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn global_options_are_parsed_before_subcommand() {
        let cli = parse(&[
            "--output",
            "json",
            "--output-long",
            "-dd",
            "--wsl",
            "nsclient",
            "-p",
            "prod",
            "-t",
            "5",
            "ping",
        ]);
        assert!(matches!(cli.output_format().unwrap(), OutputFormat::Json));
        assert!(cli.output_long);
        assert_eq!(cli.debug, 2);
        assert!(cli.wsl);
        match &cli.command {
            Commands::NSClient(opts) => {
                assert_eq!(opts.profile.as_deref(), Some("prod"));
                assert_eq!(opts.timeout_s, 5);
                assert_eq!(opts.user_agent, "nscp-client");
                assert!(matches!(opts.command, NSClientCommands::Ping {}));
            }
            _ => panic!("not an nsclient command"),
        }
    }

    #[test]
    fn format_shorthands_set_the_output_format() {
        let cli = parse(&["profile", "list"]);
        assert!(matches!(cli.output_format().unwrap(), OutputFormat::Text));
        let cli = parse(&["--json", "nsclient", "-p", "local", "checks", "list"]);
        assert!(matches!(cli.output_format().unwrap(), OutputFormat::Json));
        let cli = parse(&["--yaml", "profile", "list"]);
        assert!(matches!(cli.output_format().unwrap(), OutputFormat::Yaml));
        let cli = parse(&["--output", "yaml", "profile", "list"]);
        assert!(matches!(cli.output_format().unwrap(), OutputFormat::Yaml));
        // Also accepted after a sub command, ahead of a check's own arguments.
        let cli = parse(&["nsclient", "-p", "local", "--csv", "checks", "list"]);
        assert!(matches!(cli.output_format().unwrap(), OutputFormat::Csv));
        let cli = parse(&["nsclient", "checks", "list", "--json"]);
        assert!(matches!(cli.output_format().unwrap(), OutputFormat::Json));

        for conflicting in [
            &["--json", "--yaml", "profile", "list"][..],
            &["--json", "--output", "csv", "profile", "list"][..],
        ] {
            let args = std::iter::once("check_nsclient").chain(conflicting.iter().copied());
            assert!(Cli::try_parse_from(args).is_err(), "{conflicting:?}");
        }
        // On different levels clap lets both through; the format is refused then.
        let cli = parse(&["--csv", "nsclient", "--yaml", "ping"]);
        assert!(cli.output_format().is_err());
        let cli = parse(&["--output", "csv", "nsclient", "--json", "ping"]);
        assert!(cli.output_format().is_err());
    }

    #[test]
    fn auth_login_defaults() {
        let cli = parse(&["nsclient", "auth", "login", "--password", "pw"]);
        match &cli.command {
            Commands::NSClient(opts) => match &opts.command {
                NSClientCommands::Auth {
                    command:
                        AuthCommand::Login {
                            id,
                            url,
                            username,
                            password,
                            insecure,
                            ca,
                        },
                } => {
                    assert_eq!(id, "default");
                    assert_eq!(url, "https://localhost:8443");
                    assert_eq!(username, "admin");
                    assert_eq!(password.as_deref(), Some("pw"));
                    assert!(!insecure);
                    assert!(ca.is_none());
                }
                _ => panic!("not a login command"),
            },
            _ => panic!("not an nsclient command"),
        }
    }

    fn login_password(cli: &Cli) -> Option<String> {
        match &cli.command {
            Commands::NSClient(opts) => match &opts.command {
                NSClientCommands::Auth {
                    command: AuthCommand::Login { password, .. },
                } => password.clone(),
                _ => panic!("not a login command"),
            },
            _ => panic!("not an nsclient command"),
        }
    }

    #[test]
    #[serial_test::serial(env)]
    fn auth_login_password_is_optional_and_read_from_environment() {
        unsafe { std::env::remove_var("CHECK_NSCLIENT_PASSWORD") };
        let cli = parse(&["nsclient", "auth", "login"]);
        assert_eq!(login_password(&cli), None);

        unsafe { std::env::set_var("CHECK_NSCLIENT_PASSWORD", "from-env") };
        let cli = parse(&["nsclient", "auth", "login"]);
        assert_eq!(login_password(&cli).as_deref(), Some("from-env"));

        // An explicit flag wins over the environment.
        let cli = parse(&["nsclient", "auth", "login", "--password", "flag"]);
        assert_eq!(login_password(&cli).as_deref(), Some("flag"));
        unsafe { std::env::remove_var("CHECK_NSCLIENT_PASSWORD") };
    }

    #[test]
    fn settings_set_requires_all_parts() {
        let result = Cli::try_parse_from([
            "check_nsclient",
            "nsclient",
            "settings",
            "set",
            "--path",
            "/settings/default",
            "--key",
            "allowed hosts",
        ]);
        assert!(result.is_err());
        let cli = parse(&[
            "nsclient",
            "settings",
            "set",
            "--path",
            "/settings/default",
            "--key",
            "allowed hosts",
            "--value",
            "127.0.0.1",
        ]);
        match &cli.command {
            Commands::NSClient(opts) => match &opts.command {
                NSClientCommands::Settings {
                    command: SettingsCommand::Set { path, key, value },
                } => {
                    assert_eq!(path, "/settings/default");
                    assert_eq!(key, "allowed hosts");
                    assert_eq!(value, "127.0.0.1");
                }
                _ => panic!("not a settings set command"),
            },
            _ => panic!("not an nsclient command"),
        }
    }

    #[test]
    fn profile_commands_parse() {
        let cli = parse(&["profile", "set-default", "prod"]);
        assert!(matches!(
            cli.command,
            Commands::Profile {
                command: ProfileCommands::SetDefault { ref id }
            } if id == "prod"
        ));
        assert!(Cli::try_parse_from(["check_nsclient", "profile", "bogus"]).is_err());
    }

    #[test]
    fn facts_commands_parse_with_profile_and_output_options() {
        for path in [None, Some("os.family")] {
            let mut args = vec![
                "--output", "json", "nsclient", "-p", "prod", "facts", "show",
            ];
            args.extend(path);
            let cli = parse(&args);
            assert!(matches!(cli.output_format().unwrap(), OutputFormat::Json));
            let Commands::NSClient(options) = cli.command else {
                panic!("not an nsclient command");
            };
            assert_eq!(options.profile.as_deref(), Some("prod"));
            assert!(matches!(options.command,
                NSClientCommands::Facts { command: FactsCommand::Show { path: parsed, .. } }
                    if parsed.as_deref() == path));
        }
        let cli = parse(&["nsclient", "facts", "refresh"]);
        assert!(matches!(
            cli.command,
            Commands::NSClient(NSClientCommandOptions {
                command: NSClientCommands::Facts {
                    command: FactsCommand::Refresh { long: false }
                },
                ..
            })
        ));
        assert!(Cli::try_parse_from(["check_nsclient", "nsclient", "facts"]).is_err());
        assert!(
            Cli::try_parse_from(["check_nsclient", "nsclient", "facts", "refresh", "os"]).is_err()
        );
    }

    fn nrpe_options(cli: Cli) -> NrpeCommandOptions {
        match cli.command {
            Commands::Nrpe(options) => options,
            _ => panic!("expected the nrpe command"),
        }
    }

    #[test]
    fn nrpe_defaults_to_tls_on_the_standard_port() {
        let options = nrpe_options(parse(&["nrpe", "-H", "host", "ping"]));
        assert_eq!(options.host, "host");
        assert_eq!(options.port, 5666);
        assert_eq!(options.timeout_s, 10);
        assert_eq!(options.protocol_version, NrpeProtocolVersion::V2);
        assert_eq!(options.payload_length, 1024);
        assert!(!options.no_tls);
        assert!(!options.insecure);
        assert!(options.server_name.is_none());
        assert!(matches!(options.command, NrpeCommand::Ping {}));
    }

    #[test]
    fn nrpe_query_keeps_arguments_verbatim() {
        let options = nrpe_options(parse(&[
            "nrpe",
            "--host",
            "host",
            "-p",
            "15666",
            "-t",
            "30",
            "--protocol-version",
            "4",
            "--payload-length",
            "4096",
            "-k",
            "query",
            "check_drivesize",
            "crit=free<10%",
            "--show-all",
            "-p",
        ]));
        assert_eq!(options.port, 15666);
        assert_eq!(options.timeout_s, 30);
        assert_eq!(options.protocol_version, NrpeProtocolVersion::V4);
        assert_eq!(options.payload_length, 4096);
        assert!(options.insecure);
        match options.command {
            NrpeCommand::Query { command, args } => {
                assert_eq!(command, "check_drivesize");
                assert_eq!(args, ["crit=free<10%", "--show-all", "-p"]);
            }
            _ => panic!("expected query"),
        }
    }

    #[test]
    fn nrpe_invocation_is_recognised_from_raw_arguments() {
        let is_nrpe = |args: &[&str]| is_nrpe_invocation(args.iter().map(|a| a.to_string()));
        assert!(is_nrpe(&["nrpe"]));
        assert!(is_nrpe(&["nrpe", "--no-such-option"]));
        assert!(is_nrpe(&["-dd", "--output", "json", "nrpe", "-H"]));
        assert!(is_nrpe(&["--output=json", "--wsl", "nrpe"]));
        assert!(is_nrpe(&[
            "--output-style",
            "blank",
            "--output-long",
            "nrpe"
        ]));
        assert!(is_nrpe(&["--", "nrpe"]));
        assert!(!is_nrpe(&[]));
        assert!(!is_nrpe(&["--output", "json"]));
        assert!(!is_nrpe(&["nsclient", "nrpe"]));
        // Here `nrpe` is the value of --output, not the command.
        assert!(!is_nrpe(&["--output", "nrpe", "nsclient"]));
        assert!(!is_nrpe(&["profile", "show", "nrpe"]));
    }

    #[test]
    fn nrpe_rejects_inconsistent_options() {
        let fails = |args: &[&str]| {
            Cli::try_parse_from(
                ["check_nsclient", "nrpe", "-H", "host"]
                    .into_iter()
                    .chain(args.iter().copied())
                    .chain(["ping"]),
            )
            .is_err()
        };
        assert!(!fails(&[]));
        assert!(!fails(&["--no-tls"]));
        assert!(!fails(&[
            "--certificate",
            "c.pem",
            "--certificate-key",
            "k.pem"
        ]));
        assert!(!fails(&["--ca", "ca.pem", "--server-name", "agent"]));
        assert!(!fails(&["--insecure", "--server-name", "agent"]));
        // TLS settings make no sense without TLS.
        assert!(fails(&["--no-tls", "--insecure"]));
        assert!(fails(&["--no-tls", "--ca", "ca.pem"]));
        assert!(fails(&["--no-tls", "--server-name", "agent"]));
        // Either a CA is trusted or everybody is.
        assert!(fails(&["--insecure", "--ca", "ca.pem"]));
        // A certificate is no use without its key, and the other way around.
        assert!(fails(&["--certificate", "c.pem"]));
        assert!(fails(&["--certificate-key", "k.pem"]));
        assert!(fails(&["--protocol-version", "3"]));
        assert!(fails(&["--payload-length", "8"]));
        assert!(fails(&["--payload-length", "lots"]));
        assert!(fails(&["--timeout-s", "0"]));
        // The host is not optional, and neither is the command to run.
        assert!(Cli::try_parse_from(["check_nsclient", "nrpe", "ping"]).is_err());
        assert!(Cli::try_parse_from(["check_nsclient", "nrpe", "-H", "host", "query"]).is_err());
    }

    #[test]
    fn fleet_explain_takes_the_error_as_trailing_words() {
        // Alert text is whatever the monitoring system wrote, leading dashes included.
        let cli = parse(&[
            "fleet",
            "--url",
            "https://fleet.example",
            "explain",
            "--host",
            "web01",
            "--check",
            "disk_c",
            "CRITICAL:",
            "--",
            "C:\\",
            "-5%",
        ]);
        let Commands::Fleet(options) = cli.command else {
            panic!("not a fleet command");
        };
        assert_eq!(options.url.as_deref(), Some("https://fleet.example"));
        assert_eq!(options.timeout_s, 120, "long enough for a model to answer");
        let FleetCommands::Explain { host, check, error } = options.command else {
            panic!("not explain");
        };
        assert_eq!(host, "web01");
        assert_eq!(check.as_deref(), Some("disk_c"));
        assert_eq!(error, vec!["CRITICAL:", "--", "C:\\", "-5%"]);

        let cli = parse(&["fleet", "explain", "--host", "web01"]);
        assert!(
            matches!(cli.command, Commands::Fleet(FleetCommandOptions {
                command: FleetCommands::Explain { error, .. }, .. }) if error.is_empty()),
            "no words: the error is read from standard input"
        );
        assert!(Cli::try_parse_from(["check_nsclient", "fleet", "explain", "boom"]).is_err());
    }

    #[test]
    fn parse_kv_option_supports_key_value_pairs() {
        let parsed = parse_kv_option("foo=bar").unwrap();
        assert_eq!(parsed, ("foo".to_string(), "bar".to_string()));
    }

    #[test]
    fn parse_kv_option_supports_bare_flags() {
        let parsed = parse_kv_option("--help").unwrap();
        assert_eq!(parsed, ("help".to_string(), "".to_string()));
    }

    #[test]
    fn parse_kv_option_rejects_empty_input() {
        assert!(parse_kv_option("   ").is_err());
    }

    #[test]
    fn parse_kv_option_rejects_missing_key_before_equals() {
        assert!(parse_kv_option("=value").is_err());
    }
}
