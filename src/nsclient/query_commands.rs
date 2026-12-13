use crate::cli::{ChecksCommand, FailureArgs};
use crate::llm::prompt::{ExplainInput, FactsDocument};
use crate::llm::{self, ExplainResult, LlmConfig};
use crate::nsclient::api::ApiClientApi;
use crate::nsclient::failures_commands::{NO_FAILURES_API, render_context};
use crate::nsclient::messages::{
    ExecuteNagiosResult, ExecuteResult, FailedCheck, FailureContext, FailuresFilter, FailuresLog,
    QueryHelp, QueryResult, perf_to_simple_string,
};
use crate::rendering::Rendering;
use indexmap::IndexMap;
use serde::Serialize;

/// Route a `checks` sub command.
///
/// Returns the process exit code: `execute-nagios` maps the check result to the Nagios
/// exit code (0-3), everything else returns 0 on success.
pub async fn route_query_commands(
    output: Rendering,
    api: Box<dyn ApiClientApi>,
    command: &ChecksCommand,
    host: &str,
) -> anyhow::Result<i32> {
    match &command {
        ChecksCommand::List { long } => match api.list_queries().await {
            Ok(queries) => {
                output.render_rows(&queries, long, &["description"])?;
                Ok(0)
            }
            Err(e) => anyhow::bail!("Failed to fetch queries: {:#}", e),
        },
        &ChecksCommand::Show { id } => match api.get_query(id).await {
            Ok(query) => {
                output.render_single(&query, QueryResult::to_dict)?;
                Ok(0)
            }
            Err(e) => anyhow::bail!("Failed to fetch query {id}: {:#}", e),
        },
        &ChecksCommand::Describe { id, long } => match api.get_query_help(id).await {
            Ok(Some(help)) => {
                render_help(&output, &help, long)?;
                Ok(0)
            }
            // The agent answered, and what it said was "nothing here". It
            // cannot tell an unknown query from an agent without the endpoint,
            // but `checks show` answers on both.
            Ok(None) => anyhow::bail!(
                concat!(
                    "Nothing to describe for query {id}: either no such query, ",
                    "or an agent without the endpoint. `checks show {id}` ",
                    "works on both."
                ),
                id = id
            ),
            // A 404 here is ambiguous: the query may not exist, or the agent
            // may predate the endpoint. `checks show` answers on both.
            Err(e) => anyhow::bail!("Failed to fetch help for query {id}: {:#}", e),
        },
        ChecksCommand::Execute { failure, id, args } => {
            let on_failure = OnFailure::resolve(failure, host, id, args)?;
            execute(&output, api.as_ref(), id, args, &on_failure).await
        }
        ChecksCommand::ExecuteNagios { failure, id, args } => {
            let on_failure = OnFailure::resolve(failure, host, id, args)?;
            execute_nagios(&output, api.as_ref(), id, args, &on_failure).await
        }
        ChecksCommand::ExecuteWithContext { id, args } => {
            execute_with_context(&output, api.as_ref(), id, args).await
        }
    }
}

/// `checks execute`: the check as a table, with the model's summary as its output when
/// `--llm` explained a failure. Returns 0, whatever the check's status.
async fn execute(
    output: &Rendering,
    api: &dyn ApiClientApi,
    id: &str,
    args: &[(String, String)],
    on_failure: &OnFailure<'_>,
) -> anyhow::Result<i32> {
    let document = run_check(api, id, api.execute_query(id, args), on_failure).await?;
    if on_failure.explain.is_some() && !output.is_flat() {
        output.render_nested_single(&document.explained())?;
    } else if let Some(explanation) = &document.explanation {
        output.render_single(&document.check, |check| {
            explained_execute_dict(check, explanation)
        })?;
    } else {
        output.render_single(&document.check, ExecuteResult::to_dict)?;
    }
    report_explanation_error(output, id, &document);
    Ok(0)
}

/// `checks execute-nagios`: the check in Nagios plugin format, with the model's summary
/// in place of its message when `--llm` explained a failure. Returns the check's exit
/// code.
async fn execute_nagios(
    output: &Rendering,
    api: &dyn ApiClientApi,
    id: &str,
    args: &[(String, String)],
    on_failure: &OnFailure<'_>,
) -> anyhow::Result<i32> {
    let document = run_check(api, id, api.execute_query_nagios(id, args), on_failure).await?;
    let code = document.check.exit_code();
    if output.is_text() {
        match &document.explanation {
            Some(explanation) => render_explained_check(output, &document.check, explanation),
            None => render_check(output, &document.check)?,
        }
    } else if on_failure.explain.is_some() && !output.is_flat() {
        output.render_nested_single(&document.explained())?;
    } else if let Some(explanation) = &document.explanation {
        output.render_single(&document.check, |check| {
            explained_nagios_dict(check, explanation)
        })?;
    } else {
        output.render_single(&document.check, ExecuteNagiosResult::to_dict)?;
    }
    report_explanation_error(output, id, &document);
    Ok(code)
}

/// What `execute` and `execute-nagios` need from the result of the check they ran.
trait CheckResult: Serialize {
    /// The Nagios exit code (0-3).
    fn exit_code(&self) -> i32;
    /// The check's output as the model is shown it.
    fn output_for_model(&self) -> String;
    /// The check's messages, one per line, without performance data.
    fn messages(&self) -> Vec<&str>;
}

impl CheckResult for ExecuteNagiosResult {
    fn exit_code(&self) -> i32 {
        self.get_exit_code()
    }

    fn output_for_model(&self) -> String {
        self.lines
            .iter()
            .map(|line| line.render_nagios())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn messages(&self) -> Vec<&str> {
        self.lines
            .iter()
            .map(|line| line.message.as_str())
            .collect()
    }
}

impl CheckResult for ExecuteResult {
    fn exit_code(&self) -> i32 {
        match self.result {
            0..=3 => self.result,
            _ => 3,
        }
    }

    fn output_for_model(&self) -> String {
        self.lines
            .iter()
            .map(|line| {
                let mut perf: Vec<_> = line.perf.iter().collect();
                perf.sort_by(|a, b| a.0.cmp(b.0));
                let perf: Vec<String> = perf
                    .into_iter()
                    .map(|(key, perf)| format!("{key}: {}", perf_to_simple_string(perf)))
                    .collect();
                match perf.is_empty() {
                    true => line.message.clone(),
                    false => format!("{} ({})", line.message, perf.join("; ")),
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn messages(&self) -> Vec<&str> {
        self.lines
            .iter()
            .map(|line| line.message.as_str())
            .collect()
    }
}

/// A check result together with what came of its failure.
///
/// This is what `execute-with-context` prints with `--json`/`--yaml` and what
/// `--context-file` writes, so the two can be read by the same code.
#[derive(Debug, Serialize)]
struct CheckDocument<T> {
    #[serde(flatten)]
    check: T,
    /// The failed-check log entry for this run.
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<FailedCheck>,
    /// `GET /api/v2/failures/{index}/context`, as `failures context` returns it.
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<FailureContext>,
    /// Why the check failed but no context could be fetched.
    #[serde(skip_serializing_if = "Option::is_none")]
    context_error: Option<String>,
    /// With `--llm`: what the model made of the failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    explanation: Option<ExplainResult>,
    /// With `--llm`: why the check failed but there is no explanation.
    #[serde(skip_serializing_if = "Option::is_none")]
    explanation_error: Option<String>,
}

/// The check with its explanation but not the context: what `--llm` prints with
/// `--json`/`--yaml`.
#[derive(Debug, Serialize)]
struct Explained<'a, T> {
    #[serde(flatten)]
    check: &'a T,
    #[serde(skip_serializing_if = "Option::is_none")]
    explanation: &'a Option<ExplainResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    explanation_error: &'a Option<String>,
}

impl<T: CheckResult> CheckDocument<T> {
    fn new(check: T) -> Self {
        Self {
            check,
            failure: None,
            context: None,
            context_error: None,
            explanation: None,
            explanation_error: None,
        }
    }

    fn explained(&self) -> Explained<'_, T> {
        Explained {
            check: &self.check,
            explanation: &self.explanation,
            explanation_error: &self.explanation_error,
        }
    }
}

/// What explaining a failure needs: the model, and how to name the host to it.
#[derive(Debug)]
struct Explain<'a> {
    model: LlmConfig,
    host: &'a str,
}

/// What to do with a check that does not come back OK (`--context-file`, `--llm`).
#[derive(Debug, Default)]
struct OnFailure<'a> {
    context_file: Option<&'a str>,
    explain: Option<Explain<'a>>,
    /// Fetch the context even when nothing above needs it (`execute-with-context`).
    context: bool,
}

impl<'a> OnFailure<'a> {
    fn resolve(
        failure: &'a FailureArgs,
        host: &'a str,
        id: &str,
        args: &[(String, String)],
    ) -> anyhow::Result<Self> {
        refuse_options_after_the_check(id, args, &["context-file", "context", "llm"])?;
        // Resolved before the check runs: a missing key is a mistake to fix now, not a
        // reason found after the check already failed.
        let explain = match failure.llm_profile() {
            Some(profile) => Some(Explain {
                model: LlmConfig::resolve(profile)?,
                host,
            }),
            None => None,
        };
        Ok(Self {
            context_file: failure.context_file.as_deref(),
            explain,
            context: false,
        })
    }

    fn needs_context(&self) -> bool {
        self.context || self.context_file.is_some() || self.explain.is_some()
    }
}

/// With the trailing arguments going to the check, an option written after the check
/// name would be sent to the check instead of read here.
fn refuse_options_after_the_check(
    id: &str,
    args: &[(String, String)],
    options: &[&str],
) -> anyhow::Result<()> {
    for option in options {
        if args.iter().any(|(key, _)| key == option) {
            anyhow::bail!("--{option} must come before the check name ({id})");
        }
    }
    Ok(())
}

/// Run a check and, when it does not come back OK, do what `on_failure` asks: fetch
/// its entry from the agent's failed-check log and the metrics and diagnostics recorded
/// with it, ask the model about it, and write it all to the context file.
///
/// All of that is best effort: when something cannot be done the reason is kept, but the
/// exit code is always the check's, so a monitoring system never sees a service change
/// state because of the extra lookups.
async fn run_check<T: CheckResult>(
    api: &dyn ApiClientApi,
    id: &str,
    execute: impl Future<Output = anyhow::Result<T>>,
    on_failure: &OnFailure<'_>,
) -> anyhow::Result<CheckDocument<T>> {
    // The newest index before the check runs: anything after it with this
    // command is this run (or a concurrent one), never an older failure.
    let before = match on_failure.needs_context() {
        true => Some(
            api.list_failures(&FailuresFilter {
                limit: Some(1),
                ..Default::default()
            })
            .await,
        ),
        false => None,
    };
    let check = match execute.await {
        Ok(check) => check,
        Err(e) => anyhow::bail!("Failed to execute query {id}: {:#}", e),
    };
    let mut document = CheckDocument::new(check);
    let code = document.check.exit_code();
    let Some(before) = before.filter(|_| code != 0) else {
        return Ok(document);
    };
    match fetch_failure_context(api, id, code, before).await {
        Ok((failure, context)) => {
            document.failure = Some(failure);
            document.context = Some(context);
        }
        Err(reason) => document.context_error = Some(reason),
    }
    // Explained even without a context: the check's output and the facts still say
    // something, and the prompt tells the model what is missing.
    if let Some(explain) = &on_failure.explain {
        match explain_failure(api, explain, &document).await {
            Ok(explanation) => document.explanation = Some(explanation),
            Err(reason) => document.explanation_error = Some(reason),
        }
    }
    if let Some(path) = on_failure.context_file {
        if let Some(reason) = &document.context_error {
            eprintln!("No failure context for {id}: {reason}");
        }
        if document.failure.is_some() || document.explanation.is_some() {
            let json = serde_json::to_string_pretty(&document)? + "\n";
            if let Err(e) = std::fs::write(path, json) {
                eprintln!("Failed to write the failure context to {path}: {e}");
            }
        }
    }
    Ok(document)
}

/// Where json and yaml carry `explanation_error`, the flat formats have no room for it:
/// the reason goes to standard error, under the check's own output.
fn report_explanation_error<T>(output: &Rendering, id: &str, document: &CheckDocument<T>) {
    if output.is_flat()
        && let Some(reason) = &document.explanation_error
    {
        eprintln!("No explanation for {id}: {reason}");
    }
}

/// Run a check and, when it fails, print it together with its failure context.
async fn execute_with_context(
    output: &Rendering,
    api: &dyn ApiClientApi,
    id: &str,
    args: &[(String, String)],
) -> anyhow::Result<i32> {
    // Refused before the check runs rather than after it has already failed.
    if output.is_flat() && !output.is_text() {
        anyhow::bail!(
            "csv cannot hold a check with its failure context; use text, --json or --yaml, or execute-nagios --context-file"
        );
    }
    let on_failure = OnFailure {
        context: true,
        ..Default::default()
    };
    let document = run_check(api, id, api.execute_query_nagios(id, args), &on_failure).await?;
    if output.is_text() {
        render_check_with_context(output, &document)?;
    } else {
        output.render_nested_single(&document)?;
    }
    Ok(document.check.exit_code())
}

/// The check alone, as `execute-nagios` prints it.
fn render_check(output: &Rendering, check: &ExecuteNagiosResult) -> anyhow::Result<()> {
    for line in &check.lines {
        output.print(&line.render_nagios());
    }
    Ok(())
}

/// Render a check and its failure context for a person to read.
///
/// The check comes first, exactly as `execute-nagios` prints it, then the log
/// entry and the context as `failures context` shows it.
fn render_check_with_context(
    output: &Rendering,
    document: &CheckDocument<ExecuteNagiosResult>,
) -> anyhow::Result<()> {
    render_check(output, &document.check)?;
    if let Some(reason) = &document.context_error {
        output.print(&format!("\nNo failure context: {reason}"));
    }
    if let (Some(failure), Some(context)) = (&document.failure, &document.context) {
        render_failure(output, failure, context)?;
    }
    Ok(())
}

/// The log entry and the context, as `failures context` shows it.
fn render_failure(
    output: &Rendering,
    failure: &FailedCheck,
    context: &FailureContext,
) -> anyhow::Result<()> {
    let mut heading = format!("\nFailure {}", failure.index);
    if !failure.date.is_empty() {
        heading.push_str(&format!(" at {}", failure.date));
    }
    if !failure.subject.is_empty() {
        heading.push_str(&format!(", run by {}", failure.subject));
    }
    if let Some(arguments) = &failure.arguments
        && !arguments.is_empty()
    {
        heading.push_str(&format!("\nArguments: {}", arguments.join(" ")));
    }
    output.print(&heading);
    output.print("");
    render_context(output, context, None, &false)
}

/// The check in Nagios plugin format, followed by the model's explanation.
///
/// The first line is the check's own: its status and message, with the performance data
/// of every line, so a monitoring system shows the real error and keeps graphing. The
/// check's other lines follow without their performance data: after the first line, a
/// `|` would turn everything after it into performance data. Then the explanation, as
/// long output: the summary, the likely causes, what to check, and who wrote it.
fn render_explained_check(output: &Rendering, check: &ExecuteNagiosResult, result: &ExplainResult) {
    let x = &result.explanation;
    let messages = check.messages();
    let mut s = messages.first().copied().unwrap_or_default().to_string();
    let perf: Vec<&str> = check
        .lines
        .iter()
        .map(|line| line.perf.trim())
        .filter(|perf| !perf.is_empty())
        .collect();
    if !perf.is_empty() {
        s.push('|');
        s.push_str(&perf.join(" "));
    }
    for message in messages.iter().skip(1) {
        s.push('\n');
        s.push_str(message);
    }
    s.push_str(&format!("\n\nExplanation: {}", nagios_text(&x.summary)));
    for (title, items) in [
        ("Likely causes", &x.likely_causes),
        ("Suggested checks", &x.suggested_checks),
    ] {
        if !items.is_empty() {
            s.push_str(&format!("\n\n{title}:"));
            for item in items {
                s.push_str(&format!("\n  - {}", nagios_text(item)));
            }
        }
    }
    s.push_str(&format!(
        "\n\nExplained by {} (confidence {}); check it against the evidence before acting on it.",
        explained_by(result),
        x.confidence
    ));
    output.print(&s);
}

fn explained_by(result: &ExplainResult) -> String {
    format!("{}/{}", result.provider, result.model)
}

/// Model text made safe for plugin output: one line, and no `|`, which would start
/// performance data.
fn nagios_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('|', "/")
}

/// The explanation's lists and who wrote it, as rows of a flat (table or csv) result.
fn add_explanation_rows(map: &mut IndexMap<String, String>, result: &ExplainResult) {
    let x = &result.explanation;
    map.insert("explanation".into(), x.summary.clone());
    map.insert("likely causes".into(), x.likely_causes.join("\n"));
    map.insert("suggested checks".into(), x.suggested_checks.join("\n"));
    map.insert(
        "explained by".into(),
        format!("{} (confidence {})", explained_by(result), x.confidence),
    );
}

/// `execute`'s table as usual, followed by the model's explanation.
fn explained_execute_dict(
    check: &ExecuteResult,
    result: &ExplainResult,
) -> IndexMap<String, String> {
    let mut map = check.to_dict();
    add_explanation_rows(&mut map, result);
    map
}

/// `execute-nagios --csv` with the model's explanation after the check.
fn explained_nagios_dict(
    check: &ExecuteNagiosResult,
    result: &ExplainResult,
) -> IndexMap<String, String> {
    let mut map = check.to_dict();
    add_explanation_rows(&mut map, result);
    map
}

/// Ask the model about this failure: the check's output, the log entry, the context and,
/// when they can be read, the agent's facts.
async fn explain_failure<T: CheckResult>(
    api: &dyn ApiClientApi,
    explain: &Explain<'_>,
    document: &CheckDocument<T>,
) -> Result<ExplainResult, String> {
    let error = document.check.output_for_model();
    // Best effort: an explanation without the inventory is still worth having, and the
    // prompt says the facts are missing.
    let facts: Vec<FactsDocument> = match api.get_facts("").await {
        Ok(facts) if facts.found => vec![FactsDocument {
            source: "agent".to_string(),
            collected_at: Some(facts.collected.clone()).filter(|c| !c.is_empty()),
            facts: facts.facts,
        }],
        _ => Vec::new(),
    };
    let input = ExplainInput {
        error: &error,
        host: explain.host,
        failure: document.failure.as_ref(),
        context: document.context.as_ref(),
        facts: &facts,
    };
    llm::explain(&explain.model, &input)
        .await
        .map_err(|e| e.to_string())
}

/// Find this run's entry in the failed-check log and fetch its context.
///
/// `before` is the log as it was before the check ran. The error is a reason
/// meant for a person, since it ends up in the output rather than failing the
/// command.
async fn fetch_failure_context(
    api: &dyn ApiClientApi,
    id: &str,
    status: i32,
    before: anyhow::Result<Option<FailuresLog>>,
) -> Result<(FailedCheck, FailureContext), String> {
    let read = |log: anyhow::Result<Option<FailuresLog>>| match log {
        Ok(Some(log)) => Ok(log),
        Ok(None) => Err(NO_FAILURES_API.to_string()),
        Err(e) => Err(format!("could not read the failed-check log: {e:#}")),
    };
    let before = read(before)?;
    if !before.enabled {
        return Err(concat!(
            "the agent does not record failed checks ",
            "(enabled = false under [/settings/core/failed checks])"
        )
        .to_string());
    }
    let after = read(
        api.list_failures(&FailuresFilter {
            since: Some(before.last_index),
            command: Some(id.to_string()),
            ..Default::default()
        })
        .await,
    )?;
    // Newest first. A check another check ran on this one's behalf (depth > 0)
    // is logged too, and a scheduler or NRPE run of the same command may have
    // failed meanwhile: prefer the top-level entry the WEB server dispatched.
    let candidates: Vec<&FailedCheck> = after
        .entries
        .iter()
        .filter(|entry| entry.depth == 0 && entry.status == status)
        .collect();
    let failure = candidates
        .iter()
        .find(|entry| entry.subject.starts_with("WEBServer"))
        .or(candidates.first())
        .map(|entry| (*entry).clone())
        .ok_or_else(|| {
            format!(
                concat!(
                    "the agent did not record this failure (is status {} listed in ",
                    "statuses under [/settings/core/failed checks]?)"
                ),
                status
            )
        })?;
    match api.get_failure_context(failure.index).await {
        Ok(Some(context)) => Ok((failure, context)),
        Ok(None) => Err(format!(
            "failure {} left the log before its context could be read",
            failure.index
        )),
        Err(e) => Err(format!(
            "could not read the context of failure {}: {e:#}",
            failure.index
        )),
    }
}

/// Render what a check accepts.
///
/// The answer has two halves that do not share a shape -- the options a check
/// takes and the filter keywords it offers -- so the flat formats get a table
/// each rather than one table with half its columns empty. json and yaml get
/// the document as the agent sent it, halves intact.
///
/// `long` reveals the full descriptions, which for an option run to several
/// lines; the table otherwise shows the summary line the interactive prompt
/// shows.
fn render_help(output: &Rendering, help: &QueryHelp, long: &bool) -> anyhow::Result<()> {
    if !output.is_flat() {
        return output.render_nested_single(help);
    }
    // Two tables with different columns cannot share one csv: the second set of
    // headers would arrive mid-file and every reader would choke on it. Refused
    // rather than written out wrong, the way the nested renderers refuse text.
    if !output.is_text() {
        anyhow::bail!(
            "csv cannot hold both halves of this answer (the options and the filter keywords              are different shapes); use --output json or --output yaml"
        );
    }
    output.print(&format!("Options for {}:", help.name));
    output.render_rows(&help.parameters, long, &["details"])?;
    // An alias declares no keywords of its own -- the list belongs to the
    // command it stands for, and saying so is the difference between "this
    // check has none" and "look at that one instead".
    let source = if help.keyword_source.is_empty() || help.keyword_source == help.name {
        String::new()
    } else {
        format!(" (from {})", help.keyword_source)
    };
    output.print(&format!(
        "
Filter keywords{source}:"
    ));
    if help.fields.is_empty() {
        output.print("  none: this check is not filter based.");
        return Ok(());
    }
    output.render_rows(&help.fields, long, &["details"])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{OutputFormat, OutputStyle};
    use crate::nsclient::api::mocks::MockApiClientApiImpl;
    use crate::nsclient::messages::{
        ExecuteLine, ExecuteNagiosLine, FailedCheck, FailuresLog, ListQueriesResult, PerfData,
        QueryField, QueryHelp, QueryParameter,
    };
    use crate::rendering::StringRender;
    use anyhow::anyhow;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    fn rendering(format: OutputFormat) -> (Rendering, Rc<RefCell<String>>) {
        let output_sink = Box::new(StringRender::new());
        let output_ref = output_sink.string.clone();
        (
            Rendering::new(format, OutputStyle::Rounded, false, output_sink),
            output_ref,
        )
    }

    fn sample_query() -> ListQueriesResult {
        ListQueriesResult {
            name: "check_cpu".into(),
            title: "Check CPU".into(),
            description: "Checks the CPU".into(),
            plugin: "CheckSystem".into(),
            experimental: false,
        }
    }

    #[tokio::test]
    async fn list_text_shows_name_by_default_and_hides_description() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_list_queries()
            .returning(|| Ok(vec![sample_query()]));
        let (output, output_ref) = rendering(OutputFormat::Text);

        route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::List { long: false },
            "web01",
        )
        .await
        .unwrap();

        assert_eq!(
            output_ref.borrow().as_str(),
            r#"╭───────────┬───────────┬─────────────┬──────────────╮
│ name      │ title     │ plugin      │ experimental │
├───────────┼───────────┼─────────────┼──────────────┤
│ check_cpu │ Check CPU │ CheckSystem │              │
╰───────────┴───────────┴─────────────┴──────────────╯
"#
        );
    }

    #[tokio::test]
    async fn list_long_shows_description() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_list_queries()
            .returning(|| Ok(vec![sample_query()]));
        let (output, output_ref) = rendering(OutputFormat::Text);

        route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::List { long: true },
            "web01",
        )
        .await
        .unwrap();

        assert!(output_ref.borrow().contains("Checks the CPU"));
    }

    #[tokio::test]
    async fn show_yaml_includes_metadata() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_get_query()
            .withf(|id| id == "check_cpu")
            .returning(|_| {
                Ok(QueryResult {
                    name: "check_cpu".into(),
                    title: "Check CPU".into(),
                    description: "Checks the CPU".into(),
                    plugin: "CheckSystem".into(),
                    experimental: true,
                    metadata: HashMap::from([("k".to_string(), "v".to_string())]),
                })
            });
        let (output, output_ref) = rendering(OutputFormat::Yaml);

        route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::Show {
                id: "check_cpu".into(),
            },
            "web01",
        )
        .await
        .unwrap();

        let rendered = output_ref.borrow();
        assert!(rendered.contains("name: check_cpu"), "{rendered}");
        assert!(rendered.contains("  k: v"), "{rendered}");
    }

    fn sample_help(name: &str, keyword_source: &str, fields: Vec<QueryField>) -> QueryHelp {
        QueryHelp {
            name: name.into(),
            keyword_source: keyword_source.into(),
            parameters: vec![QueryParameter {
                name: "show-all".into(),
                default_value: String::new(),
                required: false,
                repeatable: false,
                content_type: "bool".into(),
                short_description: "Show all items.".into(),
                long_description: "Show all items.
Even the boring ones."
                    .into(),
            }],
            fields,
        }
    }

    fn free_space() -> Vec<QueryField> {
        vec![QueryField {
            name: "free".into(),
            short_description: "Free space".into(),
            long_description: "Free disk space on the drive".into(),
        }]
    }

    #[tokio::test]
    async fn describe_text_lists_options_then_keywords() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_get_query_help()
            .withf(|id| id == "check_drivesize")
            .returning(|_| {
                Ok(Some(sample_help(
                    "check_drivesize",
                    "check_drivesize",
                    free_space(),
                )))
            });
        let (output, out) = rendering(OutputFormat::Text);

        route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::Describe {
                id: "check_drivesize".into(),
                long: false,
            },
            "web01",
        )
        .await
        .unwrap();

        let rendered = out.borrow();
        assert!(
            rendered.contains("Options for check_drivesize:"),
            "{rendered}"
        );
        assert!(rendered.contains("show-all"), "{rendered}");
        assert!(rendered.contains("Filter keywords:"), "{rendered}");
        assert!(rendered.contains("free"), "{rendered}");
        // The long description is behind --long.
        assert!(!rendered.contains("Even the boring ones."), "{rendered}");
    }

    #[tokio::test]
    async fn describe_long_reveals_the_full_descriptions() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_get_query_help().returning(|_| {
            Ok(Some(sample_help(
                "check_drivesize",
                "check_drivesize",
                free_space(),
            )))
        });
        let (output, out) = rendering(OutputFormat::Text);

        route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::Describe {
                id: "check_drivesize".into(),
                long: true,
            },
            "web01",
        )
        .await
        .unwrap();

        assert!(
            out.borrow().contains("Even the boring ones."),
            "{}",
            out.borrow()
        );
    }

    #[tokio::test]
    async fn describe_names_the_command_an_alias_borrows_its_keywords_from() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_get_query_help().returning(|_| {
            Ok(Some(sample_help(
                "alias_disk",
                "check_drivesize",
                free_space(),
            )))
        });
        let (output, out) = rendering(OutputFormat::Text);

        route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::Describe {
                id: "alias_disk".into(),
                long: false,
            },
            "web01",
        )
        .await
        .unwrap();

        assert!(
            out.borrow()
                .contains("Filter keywords (from check_drivesize):"),
            "{}",
            out.borrow()
        );
    }

    #[tokio::test]
    async fn describe_says_so_when_a_check_is_not_filter_based() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_get_query_help()
            .returning(|_| Ok(Some(sample_help("check_ok", "check_ok", vec![]))));
        let (output, out) = rendering(OutputFormat::Text);

        route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::Describe {
                id: "check_ok".into(),
                long: false,
            },
            "web01",
        )
        .await
        .unwrap();

        assert!(
            out.borrow()
                .contains("none: this check is not filter based."),
            "{}",
            out.borrow()
        );
    }

    #[tokio::test]
    async fn describe_json_keeps_the_two_halves_apart() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_get_query_help().returning(|_| {
            Ok(Some(sample_help(
                "check_drivesize",
                "check_drivesize",
                free_space(),
            )))
        });
        let (output, out) = rendering(OutputFormat::Json);

        route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::Describe {
                id: "check_drivesize".into(),
                long: false,
            },
            "web01",
        )
        .await
        .unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&out.borrow()).unwrap();
        assert_eq!(parsed["parameters"][0]["content_type"], "bool");
        assert_eq!(parsed["fields"][0]["name"], "free");
        assert_eq!(parsed["keyword_source"], "check_drivesize");
    }

    #[tokio::test]
    async fn describe_error_is_reported() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_get_query_help()
            .returning(|_| Err(anyhow!("boom")));
        let (output, _) = rendering(OutputFormat::Text);

        let err = route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::Describe {
                id: "check_cpu".into(),
                long: false,
            },
            "web01",
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Failed to fetch help for query check_cpu: boom"
        );
    }

    #[tokio::test]
    async fn describe_reports_a_query_the_agent_has_nothing_to_say_about() {
        let mut api = MockApiClientApiImpl::new();
        // `Ok(None)` is the agent's 404, which is an answer rather than a
        // failure and reads differently from one.
        api.expect_get_query_help().returning(|_| Ok(None));
        let (output, _) = rendering(OutputFormat::Text);

        let err = route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::Describe {
                id: "check_cpu".into(),
                long: false,
            },
            "web01",
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Nothing to describe for query check_cpu"),
            "{err}"
        );
        assert!(err.to_string().contains("checks show check_cpu"), "{err}");
    }

    #[tokio::test]
    async fn describe_refuses_csv_rather_than_writing_two_headers_into_one_file() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_get_query_help()
            .returning(|_| Ok(Some(sample_help("check_cpu", "check_cpu", free_space()))));
        let (output, _) = rendering(OutputFormat::Csv);

        let err = route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::Describe {
                id: "check_cpu".into(),
                long: false,
            },
            "web01",
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("csv cannot hold both halves"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn execute_text_renders_output_and_perf() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_execute_query()
            .withf(|id, args| {
                id == "check_cpu" && args == [("warning".to_string(), "80".to_string())]
            })
            .returning(|_, _| {
                Ok(ExecuteResult {
                    command: "check_cpu".into(),
                    lines: vec![ExecuteLine {
                        message: "OK: CPU load is ok.".into(),
                        perf: HashMap::from([(
                            "total 5m".to_string(),
                            PerfData {
                                value: Some(3.0),
                                unit: Some("%".into()),
                                warning: Some(80.0),
                                critical: Some(90.0),
                                minimum: None,
                                maximum: None,
                            },
                        )]),
                    }],
                    result: 0,
                })
            });
        let (output, output_ref) = rendering(OutputFormat::Text);

        route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::Execute {
                failure: Default::default(),
                id: "check_cpu".into(),
                args: vec![("warning".into(), "80".into())],
            },
            "web01",
        )
        .await
        .unwrap();

        let rendered = output_ref.borrow();
        assert!(rendered.contains("│ command  │ check_cpu"), "{rendered}");
        assert!(
            rendered.contains("│ output   │ OK: CPU load is ok."),
            "{rendered}"
        );
        assert!(
            rendered.contains("│ total 5m │ 3%, warning: 80, critical: 90"),
            "{rendered}"
        );
        assert!(rendered.contains("│ result   │ OK"), "{rendered}");
    }

    fn nagios_result(status: &str) -> ExecuteNagiosResult {
        ExecuteNagiosResult {
            command: "check_cpu".into(),
            lines: vec![
                ExecuteNagiosLine {
                    message: "WARNING: CPU load is high.".into(),
                    perf: "'total 5m'=85%;80;90".into(),
                },
                ExecuteNagiosLine {
                    message: "second line".into(),
                    perf: String::new(),
                },
            ],
            result: status.into(),
        }
    }

    #[tokio::test]
    async fn execute_nagios_text_prints_nagios_format_and_returns_exit_code() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_execute_query_nagios()
            .withf(|id, args| id == "check_cpu" && args.is_empty())
            .returning(|_, _| Ok(nagios_result("WARNING")));
        let (output, output_ref) = rendering(OutputFormat::Text);

        let code = route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::ExecuteNagios {
                failure: Default::default(),
                id: "check_cpu".into(),
                args: vec![],
            },
            "web01",
        )
        .await
        .unwrap();

        assert_eq!(code, 1);
        assert_eq!(
            output_ref.borrow().as_str(),
            "WARNING: CPU load is high.|'total 5m'=85%;80;90\nsecond line\n"
        );
    }

    #[tokio::test]
    async fn execute_nagios_json_returns_exit_code() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_execute_query_nagios()
            .returning(|_, _| Ok(nagios_result("CRITICAL")));
        let (output, output_ref) = rendering(OutputFormat::Json);

        let code = route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::ExecuteNagios {
                failure: Default::default(),
                id: "check_cpu".into(),
                args: vec![],
            },
            "web01",
        )
        .await
        .unwrap();

        assert_eq!(code, 2);
        let parsed: serde_json::Value = serde_json::from_str(&output_ref.borrow()).unwrap();
        assert_eq!(parsed["result"], "CRITICAL");
        assert_eq!(parsed["lines"][0]["perf"], "'total 5m'=85%;80;90");
    }

    #[tokio::test]
    async fn successful_commands_return_zero() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_list_queries().returning(|| Ok(vec![]));
        let (output, _) = rendering(OutputFormat::Json);
        let code = route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::List { long: false },
            "web01",
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
    }

    #[tokio::test]
    async fn execute_error_is_reported() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_execute_query()
            .returning(|_, _| Err(anyhow!("boom")));
        let (output, _) = rendering(OutputFormat::Text);

        let err = route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::Execute {
                failure: Default::default(),
                id: "check_cpu".into(),
                args: vec![],
            },
            "web01",
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "Failed to execute query check_cpu: boom");
    }

    fn failure(index: u64, depth: u32, subject: &str, status: i32) -> FailedCheck {
        FailedCheck {
            index,
            depth,
            subject: subject.into(),
            command: "check_cpu".into(),
            status,
            result: "CRITICAL".into(),
            ..Default::default()
        }
    }

    fn log(last_index: u64, entries: Vec<FailedCheck>) -> FailuresLog {
        FailuresLog {
            enabled: true,
            last_index,
            entries,
            ..Default::default()
        }
    }

    fn context(value: serde_json::Value) -> FailureContext {
        serde_json::from_value(value).unwrap()
    }

    /// A mock whose check comes back `status`, with a log at index 11 before
    /// the run and `entries` after it.
    fn api_with_failure(status: &'static str, entries: Vec<FailedCheck>) -> MockApiClientApiImpl {
        let mut api = MockApiClientApiImpl::new();
        api.expect_list_failures()
            .withf(|filter| filter.limit == Some(1) && filter.since.is_none())
            .times(1)
            .returning(|_| Ok(Some(log(11, vec![failure(11, 0, "Scheduler", 2)]))));
        api.expect_list_failures()
            .withf(|filter| {
                filter.since == Some(11) && filter.command.as_deref() == Some("check_cpu")
            })
            .returning(move |_| Ok(Some(log(14, entries.clone()))));
        api.expect_execute_query_nagios()
            .returning(move |_, _| Ok(nagios_result(status)));
        api
    }

    fn execute_with_context_command() -> ChecksCommand {
        ChecksCommand::ExecuteWithContext {
            id: "check_cpu".into(),
            args: vec![],
        }
    }

    #[tokio::test]
    async fn execute_with_context_returns_the_check_and_its_context_as_json() {
        let mut api = api_with_failure(
            "CRITICAL",
            vec![
                failure(14, 0, "NRPEServer", 2),
                failure(13, 1, "WEBServer:admin", 2),
                failure(12, 0, "WEBServer:admin", 2),
            ],
        );
        api.expect_get_failure_context()
            .withf(|index| *index == 12)
            .returning(|_| {
                Ok(Some(context(
                    serde_json::json!({"state": "captured", "index": 12, "metrics": {"m": 1}}),
                )))
            });
        let (output, out) = rendering(OutputFormat::Json);

        let code = route_query_commands(
            output,
            Box::new(api),
            &execute_with_context_command(),
            "web01",
        )
        .await
        .unwrap();

        assert_eq!(code, 2);
        let parsed: serde_json::Value = serde_json::from_str(&out.borrow()).unwrap();
        assert_eq!(parsed["result"], "CRITICAL");
        assert_eq!(parsed["lines"][0]["message"], "WARNING: CPU load is high.");
        // The top-level entry the WEB server dispatched, not the NRPE run or
        // the nested check.
        assert_eq!(parsed["failure"]["index"], 12);
        assert_eq!(parsed["failure"]["result"], "CRITICAL");
        assert_eq!(parsed["context"]["metrics"]["m"], 1);
        assert!(parsed.get("context_error").is_none());
    }

    fn sample_context() -> FailureContext {
        context(serde_json::json!({
            "state": "captured",
            "age_at_failure": 5,
            "index": 12,
            "metrics": {"system.cpu.total.idle": 3},
            "metadata": {
                "system.cpu.total.idle": {"type": "gauge", "unit": "percent"}
            },
            "diagnostics": {
                "state": "captured",
                "age_at_failure": 5,
                "sections": {
                    "processes.top_cpu": {
                        "source": "CheckSystem",
                        "truncated": true,
                        "columns": [
                            {"name": "name", "type": "string"},
                            {"name": "cpu", "type": "float", "unit": "percent"}
                        ],
                        "rows": [{"name": "indexer.exe", "cpu": 87.5}]
                    }
                }
            }
        }))
    }

    #[tokio::test]
    async fn execute_with_context_prints_the_check_then_the_context_as_text() {
        let mut entry = failure(12, 0, "WEBServer:admin", 2);
        entry.date = "2026-Oct-31 06:57:51".into();
        entry.arguments = Some(vec!["warning=load > 80".into()]);
        let mut api = api_with_failure("CRITICAL", vec![entry]);
        api.expect_get_failure_context()
            .returning(|_| Ok(Some(sample_context())));
        let (output, out) = rendering(OutputFormat::Text);

        let code = route_query_commands(
            output,
            Box::new(api),
            &execute_with_context_command(),
            "web01",
        )
        .await
        .unwrap();

        assert_eq!(code, 2);
        let rendered = out.borrow();
        assert!(
            rendered.starts_with("WARNING: CPU load is high.|'total 5m'=85%;80;90\nsecond line\n"),
            "the check comes first, as execute-nagios prints it:\n{rendered}"
        );
        for expected in [
            "Failure 12 at 2026-Oct-31 06:57:51, run by WEBServer:admin",
            "Arguments: warning=load > 80",
            "captured (5s before)",
            "Metrics at the time of the failure:",
            "system.cpu.total.idle",
            "Diagnostics: processes.top_cpu (CheckSystem, truncated)",
            "indexer.exe",
        ] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?} in:\n{rendered}"
            );
        }
    }

    #[tokio::test]
    async fn execute_with_context_text_says_why_there_is_no_context() {
        let mut api = api_with_failure("CRITICAL", vec![failure(12, 0, "WEBServer:admin", 2)]);
        api.expect_get_failure_context().returning(|_| {
            Ok(Some(context(serde_json::json!({
                "state": "disabled",
                "index": 12,
                "diagnostics": {"state": "disabled"}
            }))))
        });
        let (output, out) = rendering(OutputFormat::Text);
        route_query_commands(
            output,
            Box::new(api),
            &execute_with_context_command(),
            "web01",
        )
        .await
        .unwrap();
        let rendered = out.borrow().clone();
        assert!(
            rendered.contains("No metrics captured (disabled)"),
            "{rendered}"
        );

        let mut api = MockApiClientApiImpl::new();
        api.expect_list_failures()
            .returning(|_| Ok(Some(FailuresLog::default())));
        api.expect_execute_query_nagios()
            .returning(|_, _| Ok(nagios_result("CRITICAL")));
        let (output, out) = rendering(OutputFormat::Text);
        route_query_commands(
            output,
            Box::new(api),
            &execute_with_context_command(),
            "web01",
        )
        .await
        .unwrap();
        assert!(
            out.borrow()
                .contains("\nNo failure context: the agent does not record failed checks"),
            "{}",
            out.borrow()
        );
    }

    #[tokio::test]
    async fn execute_with_context_refuses_csv_before_running_the_check() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_execute_query_nagios().never();
        let (output, _) = rendering(OutputFormat::Csv);
        let err = route_query_commands(
            output,
            Box::new(api),
            &execute_with_context_command(),
            "web01",
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("csv cannot hold"), "{err}");
    }

    #[tokio::test]
    async fn execute_with_context_does_not_look_up_an_ok_check() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_list_failures()
            .times(1)
            .returning(|_| Ok(Some(log(11, vec![]))));
        api.expect_execute_query_nagios()
            .returning(|_, _| Ok(nagios_result("OK")));
        api.expect_get_failure_context().never();
        let (output, out) = rendering(OutputFormat::Yaml);

        let code = route_query_commands(
            output,
            Box::new(api),
            &execute_with_context_command(),
            "web01",
        )
        .await
        .unwrap();

        assert_eq!(code, 0);
        let rendered = out.borrow();
        assert!(rendered.contains("result: OK"), "{rendered}");
        assert!(!rendered.contains("failure"), "{rendered}");
        assert!(!rendered.contains("context"), "{rendered}");
    }

    #[tokio::test]
    async fn execute_with_context_reports_why_there_is_no_context_and_keeps_the_exit_code() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_list_failures()
            .returning(|_| Err(anyhow!("Invalid response status: 403 Forbidden")));
        api.expect_execute_query_nagios()
            .returning(|_, _| Ok(nagios_result("WARNING")));
        let (output, out) = rendering(OutputFormat::Json);

        let code = route_query_commands(
            output,
            Box::new(api),
            &execute_with_context_command(),
            "web01",
        )
        .await
        .unwrap();

        assert_eq!(code, 1);
        let parsed: serde_json::Value = serde_json::from_str(&out.borrow()).unwrap();
        let reason = parsed["context_error"].as_str().unwrap();
        assert!(reason.contains("403 Forbidden"), "{reason}");
        assert!(parsed.get("context").is_none());
    }

    #[tokio::test]
    async fn execute_with_context_says_when_the_log_is_off_missing_or_has_no_entry() {
        let reason = |log: Option<FailuresLog>| async move {
            let mut api = MockApiClientApiImpl::new();
            api.expect_list_failures()
                .returning(move |_| Ok(log.clone()));
            api.expect_execute_query_nagios()
                .returning(|_, _| Ok(nagios_result("CRITICAL")));
            let (output, out) = rendering(OutputFormat::Json);
            route_query_commands(
                output,
                Box::new(api),
                &execute_with_context_command(),
                "web01",
            )
            .await
            .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&out.borrow()).unwrap();
            parsed["context_error"].as_str().unwrap().to_string()
        };
        let off = reason(Some(FailuresLog::default())).await;
        assert!(off.contains("enabled = false"), "{off}");
        let missing = reason(None).await;
        assert!(missing.contains("answered 404"), "{missing}");

        // A WARNING entry is not this CRITICAL run.
        let api = api_with_failure("CRITICAL", vec![failure(12, 0, "WEBServer:admin", 1)]);
        let (output, out) = rendering(OutputFormat::Json);
        route_query_commands(
            output,
            Box::new(api),
            &execute_with_context_command(),
            "web01",
        )
        .await
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&out.borrow()).unwrap();
        assert!(
            parsed["context_error"]
                .as_str()
                .unwrap()
                .contains("did not record"),
            "{parsed}"
        );
    }

    #[tokio::test]
    async fn context_file_is_written_and_nagios_output_printed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ctx.json");
        let mut api = api_with_failure("CRITICAL", vec![failure(12, 0, "WEBServer:admin", 2)]);
        api.expect_get_failure_context().returning(|_| {
            Ok(Some(context(
                serde_json::json!({"state": "evicted", "index": 12}),
            )))
        });
        let (output, out) = rendering(OutputFormat::Text);

        let path = file.to_string_lossy().into_owned();
        let code = execute_nagios(&output, &api, "check_cpu", &[], &context_file(&path))
            .await
            .unwrap();

        assert_eq!(code, 2);
        assert_eq!(
            out.borrow().as_str(),
            "WARNING: CPU load is high.|'total 5m'=85%;80;90\nsecond line\n"
        );
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(written["result"], "CRITICAL");
        assert_eq!(written["failure"]["index"], 12);
        assert_eq!(written["context"]["state"], "evicted");
    }

    #[tokio::test]
    async fn context_file_is_left_alone_for_an_ok_check() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ctx.json");
        let mut api = MockApiClientApiImpl::new();
        api.expect_list_failures()
            .returning(|_| Ok(Some(log(11, vec![]))));
        api.expect_execute_query_nagios()
            .returning(|_, _| Ok(nagios_result("OK")));
        let (output, _) = rendering(OutputFormat::Text);

        let path = file.to_string_lossy().into_owned();
        let code = execute_nagios(&output, &api, "check_cpu", &[], &context_file(&path))
            .await
            .unwrap();

        assert_eq!(code, 0);
        assert!(!file.exists());
    }

    fn context_file(path: &str) -> OnFailure<'_> {
        OnFailure {
            context_file: Some(path),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn execute_refuses_failure_options_after_the_check_name() {
        for (command, option) in [
            ("execute", "context-file"),
            ("execute-nagios", "context"),
            ("execute-nagios", "llm"),
        ] {
            let args = vec![(option.to_string(), "x".to_string())];
            let command = match command {
                "execute" => ChecksCommand::Execute {
                    failure: Default::default(),
                    id: "check_cpu".into(),
                    args,
                },
                _ => ChecksCommand::ExecuteNagios {
                    failure: Default::default(),
                    id: "check_cpu".into(),
                    args,
                },
            };
            let (output, _) = rendering(OutputFormat::Text);
            let err = route_query_commands(
                output,
                Box::new(MockApiClientApiImpl::new()),
                &command,
                "web01",
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("--{option} must come before the check name")),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn execute_writes_its_own_result_to_the_context_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ctx.json");
        let mut api = MockApiClientApiImpl::new();
        api.expect_list_failures()
            .times(1)
            .returning(|_| Ok(Some(log(14, vec![]))));
        api.expect_list_failures()
            .returning(|_| Ok(Some(log(15, vec![failure(15, 0, "WEBServer:admin", 1)]))));
        api.expect_execute_query()
            .returning(|_, _| Ok(sample_query_result(1)));
        api.expect_get_failure_context()
            .returning(|_| Ok(Some(sample_context())));
        let (output, out) = rendering(OutputFormat::Text);

        let path = file.to_string_lossy().into_owned();
        let code = execute(&output, &api, "check_cpu", &[], &context_file(&path))
            .await
            .unwrap();

        assert_eq!(code, 0);
        assert!(
            out.borrow().contains("│ output   │ CPU load is high"),
            "{}",
            out.borrow()
        );
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(written["result"], 1);
        assert_eq!(written["failure"]["index"], 15);
    }

    async fn model_server(status: u16, body: serde_json::Value) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/api/chat"))
            .respond_with(wiremock::ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        server
    }

    fn ollama(server: &wiremock::MockServer) -> LlmConfig {
        LlmConfig {
            provider: llm::ProviderKind::Ollama,
            model: "llama3.1".into(),
            base_url: Some(server.uri()),
            api_key: None,
            daily_limit: None,
        }
    }

    fn explained_api() -> MockApiClientApiImpl {
        let mut api = api_with_failure("CRITICAL", vec![failure(12, 0, "WEBServer:admin", 2)]);
        api.expect_get_failure_context()
            .returning(|_| Ok(Some(sample_context())));
        api.expect_get_facts()
            .withf(|path| path.is_empty())
            .times(1)
            .returning(|_| Err(anyhow!("facts are off")));
        api
    }

    fn model_answer() -> serde_json::Value {
        serde_json::json!({"message": {"content": serde_json::json!({
            "summary": "indexer.exe is using most of the CPU.",
            "relevant_evidence": ["processes.top_cpu: indexer.exe at 87.5%"],
            "likely_causes": ["A search index rebuild"],
            "suggested_checks": ["Check whether a reindex is running"],
            "confidence": "medium"
        }).to_string()}})
    }

    fn explain(model: LlmConfig, host: &str) -> OnFailure<'_> {
        OnFailure {
            explain: Some(Explain { model, host }),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn llm_puts_the_explanation_under_the_checks_own_output() {
        let server = model_server(200, model_answer()).await;
        let model = ollama(&server);
        let (output, out) = rendering(OutputFormat::Text);
        let code = execute_nagios(
            &output,
            &explained_api(),
            "check_cpu",
            &[],
            &explain(model, "web01 (https://web01:8443)"),
        )
        .await
        .unwrap();

        assert_eq!(code, 2);
        assert_eq!(
            out.borrow().as_str(),
            concat!(
                "WARNING: CPU load is high.|'total 5m'=85%;80;90\n",
                "second line\n",
                "\n",
                "Explanation: indexer.exe is using most of the CPU.\n",
                "\n",
                "Likely causes:\n",
                "  - A search index rebuild\n",
                "\n",
                "Suggested checks:\n",
                "  - Check whether a reindex is running\n",
                "\n",
                "Explained by ollama/llama3.1 (confidence medium); check it against the evidence before acting on it.\n",
            )
        );

        // The model was given the check, the failure and its context.
        let requests = server.received_requests().await.unwrap();
        let body: serde_json::Value = requests[0].body_json().unwrap();
        let prompt = body["messages"][1]["content"].as_str().unwrap();
        for expected in [
            "WARNING: CPU load is high.",
            "Host: web01 (https://web01:8443)",
            "Check: check_cpu",
            "indexer.exe | 87.5",
            "No inventory facts could be read",
        ] {
            assert!(
                prompt.contains(expected),
                "missing {expected:?} in:\n{prompt}"
            );
        }
    }

    #[tokio::test]
    async fn llm_json_has_the_explanation_but_not_the_context() {
        let server = model_server(200, model_answer()).await;
        let model = ollama(&server);
        let (output, out) = rendering(OutputFormat::Json);
        execute_nagios(
            &output,
            &explained_api(),
            "check_cpu",
            &[],
            &explain(model.clone(), "web01"),
        )
        .await
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&out.borrow()).unwrap();
        assert_eq!(
            parsed["explanation"]["summary"],
            "indexer.exe is using most of the CPU."
        );
        assert_eq!(parsed["explanation"]["provider"], "ollama");
        assert_eq!(parsed["result"], "CRITICAL");
        assert!(parsed.get("context").is_none(), "{parsed}");
        assert!(parsed.get("failure").is_none(), "{parsed}");
    }

    fn sample_query_result(result: i32) -> ExecuteResult {
        ExecuteResult {
            command: "check_cpu".into(),
            lines: vec![ExecuteLine {
                message: "CPU load is high.".into(),
                perf: HashMap::from([(
                    "total 5m".to_string(),
                    PerfData {
                        value: Some(85.0),
                        unit: Some("%".into()),
                        warning: Some(80.0),
                        critical: Some(90.0),
                        minimum: None,
                        maximum: None,
                    },
                )]),
            }],
            result,
        }
    }

    #[tokio::test]
    async fn llm_with_csv_adds_the_explanation_to_the_row() {
        let server = model_server(200, model_answer()).await;
        let (output, out) = rendering(OutputFormat::Csv);
        execute_nagios(
            &output,
            &explained_api(),
            "check_cpu",
            &[],
            &explain(ollama(&server), "web01"),
        )
        .await
        .unwrap();
        let rendered = out.borrow().clone();
        for expected in [
            "explanation",
            "indexer.exe is using most of the CPU.",
            "ollama/llama3.1 (confidence medium)",
        ] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?} in:\n{rendered}"
            );
        }
    }

    #[tokio::test]
    async fn llm_adds_the_explanation_to_execute_and_writes_the_context_file() {
        let server = model_server(200, model_answer()).await;
        let mut api = MockApiClientApiImpl::new();
        api.expect_list_failures()
            .times(1)
            .returning(|_| Ok(Some(log(14, vec![]))));
        api.expect_list_failures()
            .returning(|_| Ok(Some(log(15, vec![failure(15, 0, "WEBServer:admin", 2)]))));
        api.expect_execute_query()
            .returning(|_, _| Ok(sample_query_result(2)));
        api.expect_get_failure_context()
            .returning(|_| Ok(Some(sample_context())));
        api.expect_get_facts()
            .returning(|_| Err(anyhow!("facts are off")));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ctx.json");
        let path = file.to_string_lossy().into_owned();
        let on_failure = OnFailure {
            context_file: Some(&path),
            explain: Some(Explain {
                model: ollama(&server),
                host: "web01",
            }),
            ..Default::default()
        };
        let (output, out) = rendering(OutputFormat::Text);

        let code = execute(&output, &api, "check_cpu", &[], &on_failure)
            .await
            .unwrap();

        assert_eq!(code, 0);
        let rendered = out.borrow().clone();
        for expected in [
            "│ output           │ CPU load is high.",
            "│ total 5m         │ 85%",
            "│ result           │ CRITICAL",
            "│ explanation      │ indexer.exe is using most of the CPU.",
            "│ likely causes    │ A search index rebuild",
        ] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?} in:\n{rendered}"
            );
        }
        // The model saw the perf data, which `execute` keeps out of the message.
        let requests = server.received_requests().await.unwrap();
        let body: serde_json::Value = requests[0].body_json().unwrap();
        let prompt = body["messages"][1]["content"].as_str().unwrap();
        assert!(
            prompt.contains("CPU load is high. (total 5m: 85%, warning: 80"),
            "{prompt}"
        );

        // The file has the context and the explanation.
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(written["failure"]["index"], 15);
        assert_eq!(written["explanation"]["confidence"], "medium");
        assert_eq!(written["context"]["state"], "captured", "{written}");
    }

    #[tokio::test]
    async fn a_model_that_fails_leaves_the_check_as_it_is() {
        let server = model_server(
            404,
            serde_json::json!({"error": "model 'llama3.1' not found"}),
        )
        .await;
        let model = ollama(&server);
        let (output, out) = rendering(OutputFormat::Text);
        let code = execute_nagios(
            &output,
            &explained_api(),
            "check_cpu",
            &[],
            &explain(model.clone(), "web01"),
        )
        .await
        .unwrap();
        assert_eq!(code, 2);
        assert_eq!(
            out.borrow().as_str(),
            "WARNING: CPU load is high.|'total 5m'=85%;80;90\nsecond line\n"
        );

        // The reason is in the document for --json.
        let (output, out) = rendering(OutputFormat::Json);
        execute_nagios(
            &output,
            &explained_api(),
            "check_cpu",
            &[],
            &explain(model.clone(), "web01"),
        )
        .await
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&out.borrow()).unwrap();
        let reason = parsed["explanation_error"].as_str().unwrap();
        assert!(
            reason.contains("the model provider rejected the request (404)"),
            "{reason}"
        );
    }

    #[tokio::test]
    async fn an_ok_check_is_not_explained() {
        let mut api = MockApiClientApiImpl::new();
        api.expect_list_failures()
            .returning(|_| Ok(Some(log(11, vec![]))));
        api.expect_execute_query_nagios()
            .returning(|_, _| Ok(nagios_result("OK")));
        api.expect_get_facts().never();
        let model = LlmConfig {
            provider: llm::ProviderKind::Ollama,
            model: "m".into(),
            // Nothing listens here: a call would fail the test with a transport error.
            base_url: Some("http://127.0.0.1:9".into()),
            api_key: None,
            daily_limit: None,
        };
        let (output, out) = rendering(OutputFormat::Text);
        let code = execute_nagios(
            &output,
            &api,
            "check_cpu",
            &[],
            &explain(model.clone(), "web01"),
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(
            out.borrow().as_str(),
            "WARNING: CPU load is high.|'total 5m'=85%;80;90\nsecond line\n"
        );
    }

    #[test]
    fn every_lines_perf_goes_on_the_first_line_and_the_model_cannot_add_any() {
        let check = ExecuteNagiosResult {
            command: "check_drivesize".into(),
            lines: vec![
                ExecuteNagiosLine {
                    message: "CRITICAL: C: is full".into(),
                    perf: "'C: used'=99%;80;90".into(),
                },
                ExecuteNagiosLine {
                    message: "D: is fine".into(),
                    perf: "'D: used'=10%;80;90".into(),
                },
            ],
            result: "CRITICAL".into(),
        };
        let result = ExplainResult {
            explanation: llm::prompt::Explanation {
                summary: "C: filled up | fast".into(),
                relevant_evidence: vec![],
                likely_causes: vec![],
                suggested_checks: vec!["Look at\nC:\\Temp".into()],
                confidence: "low".into(),
            },
            provider: "anthropic".into(),
            model: "claude-haiku-5-5".into(),
            input_tokens: None,
            output_tokens: None,
        };
        let (output, out) = rendering(OutputFormat::Text);
        render_explained_check(&output, &check, &result);
        assert_eq!(
            out.borrow().as_str(),
            concat!(
                "CRITICAL: C: is full|'C: used'=99%;80;90 'D: used'=10%;80;90\n",
                "D: is fine\n",
                "\n",
                "Explanation: C: filled up / fast\n",
                "\n",
                "Suggested checks:\n",
                "  - Look at C:\\Temp\n",
                "\n",
                "Explained by anthropic/claude-haiku-5-5 (confidence low); check it against the evidence before acting on it.\n",
            )
        );
    }

    #[test]
    fn model_text_is_kept_to_one_line_without_perf_separators() {
        assert_eq!(
            nagios_text("disk C: is full |\n  see  the  log"),
            "disk C: is full / see the log"
        );
    }
}
