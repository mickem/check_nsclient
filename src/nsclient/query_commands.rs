use crate::cli::ChecksCommand;
use crate::llm::prompt::{ExplainInput, FactsDocument};
use crate::llm::{self, ExplainResult, LlmConfig};
use crate::nsclient::api::ApiClientApi;
use crate::nsclient::failures_commands::{NO_FAILURES_API, render_context};
use crate::nsclient::messages::{
    ExecuteNagiosResult, ExecuteResult, FailedCheck, FailureContext, FailuresFilter, FailuresLog,
    QueryHelp, QueryResult,
};
use crate::rendering::Rendering;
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
        &ChecksCommand::Execute { id, args } => match api.execute_query(id, args).await {
            Ok(result) => {
                output.render_single(&result, ExecuteResult::to_dict)?;
                Ok(0)
            }
            Err(e) => anyhow::bail!("Failed to execute query {id}: {:#}", e),
        },
        &ChecksCommand::ExecuteNagios { id, args } => {
            match api.execute_query_nagios(id, args).await {
                Ok(result) => {
                    if output.is_text() {
                        for line in &result.lines {
                            output.print(&line.render_nagios());
                        }
                    } else {
                        output.render_single(&result, ExecuteNagiosResult::to_dict)?;
                    }
                    Ok(result.get_exit_code())
                }
                Err(e) => anyhow::bail!("Failed to execute query {id}: {:#}", e),
            }
        }
        ChecksCommand::ExecuteWithContext {
            context_file,
            explain,
            llm,
            id,
            args,
        } => {
            refuse_options_after_the_check(id, args)?;
            // Resolved before the check runs: a missing key is a mistake to fix now, not a
            // reason found after the check already failed.
            let model = match explain {
                true => Some(LlmConfig::resolve(llm.as_deref())?),
                false => None,
            };
            let explain = model.as_ref().map(|model| Explain { model, host });
            execute_with_context(
                &output,
                api.as_ref(),
                id,
                args,
                context_file.as_deref(),
                explain,
            )
            .await
        }
    }
}

/// A check result together with what the agent recorded when it failed.
///
/// This is both what `execute-with-context` prints with `--json`/`--yaml` and
/// what it writes to `--context-file`, so the two can be read by the same code.
#[derive(Debug, Serialize)]
struct CheckWithContext<'a> {
    #[serde(flatten)]
    check: &'a ExecuteNagiosResult,
    /// The failed-check log entry for this run.
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<FailedCheck>,
    /// `GET /api/v2/failures/{index}/context`, as `failures context` returns it.
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<FailureContext>,
    /// Why the check failed but no context could be fetched.
    #[serde(skip_serializing_if = "Option::is_none")]
    context_error: Option<String>,
    /// With `--explain`: what the model made of the failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    explanation: Option<ExplainResult>,
    /// With `--explain`: why there is no explanation.
    #[serde(skip_serializing_if = "Option::is_none")]
    explanation_error: Option<String>,
}

/// What `--explain` needs: the model, and how to name the host to it.
#[derive(Debug, Clone, Copy)]
struct Explain<'a> {
    model: &'a LlmConfig,
    host: &'a str,
}

/// With the trailing arguments going to the check, an option written after the check
/// name would be sent to the check instead of read here.
fn refuse_options_after_the_check(id: &str, args: &[(String, String)]) -> anyhow::Result<()> {
    for option in ["context-file", "explain", "llm"] {
        if args.iter().any(|(key, _)| key == option) {
            anyhow::bail!("--{option} must come before the check name ({id})");
        }
    }
    Ok(())
}

/// Run a check and, when it does not come back OK, fetch its entry from the
/// agent's failed-check log and the metrics and diagnostics recorded with it.
///
/// The context is best effort: when it cannot be fetched the reason is
/// reported, but the exit code is always the check's, so a monitoring system
/// never sees a service change state because of the extra lookups.
async fn execute_with_context(
    output: &Rendering,
    api: &dyn ApiClientApi,
    id: &str,
    args: &[(String, String)],
    context_file: Option<&str>,
    explain: Option<Explain<'_>>,
) -> anyhow::Result<i32> {
    refuse_options_after_the_check(id, args)?;
    // Refused before the check runs rather than after it has already failed.
    if context_file.is_none() && output.is_flat() && !output.is_text() {
        anyhow::bail!(
            "csv cannot hold a check with its failure context; use text, --json or --yaml, or --context-file"
        );
    }
    // The newest index before the check runs: anything after it with this
    // command is this run (or a concurrent one), never an older failure.
    let before = api
        .list_failures(&FailuresFilter {
            limit: Some(1),
            ..Default::default()
        })
        .await;
    let check = match api.execute_query_nagios(id, args).await {
        Ok(check) => check,
        Err(e) => anyhow::bail!("Failed to execute query {id}: {:#}", e),
    };
    let code = check.get_exit_code();
    let mut document = CheckWithContext {
        check: &check,
        failure: None,
        context: None,
        context_error: None,
        explanation: None,
        explanation_error: None,
    };
    if code != 0 {
        match fetch_failure_context(api, id, code, before).await {
            Ok((failure, context)) => {
                document.failure = Some(failure);
                document.context = Some(context);
            }
            Err(reason) => document.context_error = Some(reason),
        }
        // Explained even without a context: the check's output and the facts still say
        // something, and the prompt tells the model what is missing.
        if let Some(explain) = explain {
            match explain_failure(api, explain, &document).await {
                Ok(explanation) => document.explanation = Some(explanation),
                Err(reason) => document.explanation_error = Some(reason),
            }
        }
    }

    let Some(path) = context_file else {
        if output.is_text() {
            render_check_with_context(output, &document)?;
        } else {
            output.render_nested_single(&document)?;
        }
        return Ok(code);
    };

    if output.is_text() {
        for line in &check.lines {
            output.print(&line.render_nagios());
        }
    } else {
        output.render_single(&check, ExecuteNagiosResult::to_dict)?;
    }
    if let Some(reason) = &document.context_error {
        eprintln!("No failure context for {id}: {reason}");
    }
    if let Some(reason) = &document.explanation_error {
        eprintln!("No explanation for {id}: {reason}");
    }
    if document.failure.is_some() || document.explanation.is_some() {
        let json = serde_json::to_string_pretty(&document)? + "\n";
        if let Err(e) = std::fs::write(path, json) {
            eprintln!("Failed to write the failure context to {path}: {e}");
        }
    }
    Ok(code)
}

/// Render a check and its failure context for a person to read.
///
/// The check comes first, exactly as `execute-nagios` prints it, then the log
/// entry and the context as `failures context` shows it.
fn render_check_with_context(
    output: &Rendering,
    document: &CheckWithContext,
) -> anyhow::Result<()> {
    for line in &document.check.lines {
        output.print(&line.render_nagios());
    }
    if let Some(reason) = &document.context_error {
        output.print(&format!("\nNo failure context: {reason}"));
    }
    if let (Some(failure), Some(context)) = (&document.failure, &document.context) {
        render_failure(output, failure, context)?;
    }
    if let Some(reason) = &document.explanation_error {
        output.print(&format!("\nNo explanation: {reason}"));
    }
    if let Some(explanation) = &document.explanation {
        render_explanation(output, explanation);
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

/// The model's explanation, after everything else: it is what a person reads first when
/// the output stops scrolling.
fn render_explanation(output: &Rendering, result: &ExplainResult) {
    let x = &result.explanation;
    let mut s = format!(
        "\nExplanation ({}/{}, confidence {}):\n{}\n",
        result.provider, result.model, x.confidence, x.summary
    );
    for (title, items) in [
        ("Relevant evidence", &x.relevant_evidence),
        ("Likely causes", &x.likely_causes),
        ("Suggested checks", &x.suggested_checks),
    ] {
        if !items.is_empty() {
            s.push_str(&format!("\n{title}:\n"));
            for item in items {
                s.push_str(&format!("  - {item}\n"));
            }
        }
    }
    s.push_str("\nWritten by a language model; check it against the evidence before acting on it.");
    output.print(&s);
}

/// Ask the model about this failure: the check's output, the log entry, the context and,
/// when they can be read, the agent's facts.
async fn explain_failure(
    api: &dyn ApiClientApi,
    explain: Explain<'_>,
    document: &CheckWithContext<'_>,
) -> Result<ExplainResult, String> {
    let error = document
        .check
        .lines
        .iter()
        .map(|line| line.render_nagios())
        .collect::<Vec<_>>()
        .join("\n");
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
    llm::explain(explain.model, &input)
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

    fn execute_with_context_command(context_file: Option<String>) -> ChecksCommand {
        ChecksCommand::ExecuteWithContext {
            context_file,
            explain: false,
            llm: None,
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
            &execute_with_context_command(None),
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
            &execute_with_context_command(None),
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
            &execute_with_context_command(None),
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
            &execute_with_context_command(None),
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
            &execute_with_context_command(None),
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
            &execute_with_context_command(None),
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
            &execute_with_context_command(None),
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
                &execute_with_context_command(None),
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
            &execute_with_context_command(None),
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
    async fn execute_with_context_writes_the_file_and_prints_nagios_output() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ctx.json");
        let mut api = api_with_failure("CRITICAL", vec![failure(12, 0, "WEBServer:admin", 2)]);
        api.expect_get_failure_context().returning(|_| {
            Ok(Some(context(
                serde_json::json!({"state": "evicted", "index": 12}),
            )))
        });
        let (output, out) = rendering(OutputFormat::Text);

        let code = route_query_commands(
            output,
            Box::new(api),
            &execute_with_context_command(Some(file.to_string_lossy().into_owned())),
            "web01",
        )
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
    async fn execute_with_context_leaves_the_file_alone_for_an_ok_check() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ctx.json");
        let mut api = MockApiClientApiImpl::new();
        api.expect_list_failures()
            .returning(|_| Ok(Some(log(11, vec![]))));
        api.expect_execute_query_nagios()
            .returning(|_, _| Ok(nagios_result("OK")));
        let (output, _) = rendering(OutputFormat::Text);

        let code = route_query_commands(
            output,
            Box::new(api),
            &execute_with_context_command(Some(file.to_string_lossy().into_owned())),
            "web01",
        )
        .await
        .unwrap();

        assert_eq!(code, 0);
        assert!(!file.exists());
    }

    #[tokio::test]
    async fn execute_with_context_refuses_a_context_file_after_the_check_name() {
        let api = MockApiClientApiImpl::new();
        let (output, _) = rendering(OutputFormat::Text);
        let err = route_query_commands(
            output,
            Box::new(api),
            &ChecksCommand::ExecuteWithContext {
                context_file: None,
                explain: false,
                llm: None,
                id: "check_cpu".into(),
                args: vec![("explain".into(), "".into())],
            },
            "web01",
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("--explain must come before the check name"),
            "{err}"
        );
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

    #[tokio::test]
    async fn execute_with_context_explains_a_failure_after_the_context() {
        let server = model_server(200, model_answer()).await;
        let model = ollama(&server);
        let (output, out) = rendering(OutputFormat::Text);
        let code = execute_with_context(
            &output,
            &explained_api(),
            "check_cpu",
            &[],
            None,
            Some(Explain {
                model: &model,
                host: "web01 (https://web01:8443)",
            }),
        )
        .await
        .unwrap();

        assert_eq!(code, 2);
        let rendered = out.borrow().clone();
        let explanation = rendered
            .find("Explanation (ollama/llama3.1, confidence medium):\nindexer.exe is using most of the CPU.")
            .unwrap_or_else(|| panic!("{rendered}"));
        assert!(explanation > rendered.find("Diagnostics: processes.top_cpu").unwrap());
        for expected in [
            "Likely causes:\n  - A search index rebuild",
            "Suggested checks:\n  - Check whether a reindex is running",
            "Written by a language model",
        ] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?} in:\n{rendered}"
            );
        }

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
    async fn execute_with_context_puts_the_explanation_in_the_document_and_the_file() {
        let server = model_server(200, model_answer()).await;
        let model = ollama(&server);
        let (output, out) = rendering(OutputFormat::Json);
        execute_with_context(
            &output,
            &explained_api(),
            "check_cpu",
            &[],
            None,
            Some(Explain {
                model: &model,
                host: "web01",
            }),
        )
        .await
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&out.borrow()).unwrap();
        assert_eq!(
            parsed["explanation"]["summary"],
            "indexer.exe is using most of the CPU."
        );
        assert_eq!(parsed["explanation"]["provider"], "ollama");
        assert_eq!(parsed["failure"]["index"], 12);

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ctx.json");
        let (output, out) = rendering(OutputFormat::Text);
        execute_with_context(
            &output,
            &explained_api(),
            "check_cpu",
            &[],
            Some(&file.to_string_lossy()),
            Some(Explain {
                model: &model,
                host: "web01",
            }),
        )
        .await
        .unwrap();
        // stdout stays the Nagios output.
        assert_eq!(
            out.borrow().as_str(),
            "WARNING: CPU load is high.|'total 5m'=85%;80;90\nsecond line\n"
        );
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(written["explanation"]["confidence"], "medium");
    }

    #[tokio::test]
    async fn a_model_that_fails_is_reported_and_the_exit_code_is_the_checks() {
        let server = model_server(
            404,
            serde_json::json!({"error": "model 'llama3.1' not found"}),
        )
        .await;
        let model = ollama(&server);
        let (output, out) = rendering(OutputFormat::Text);
        let code = execute_with_context(
            &output,
            &explained_api(),
            "check_cpu",
            &[],
            None,
            Some(Explain {
                model: &model,
                host: "web01",
            }),
        )
        .await
        .unwrap();
        assert_eq!(code, 2);
        let rendered = out.borrow().clone();
        assert!(
            rendered.contains("No explanation: the model provider rejected the request (404)"),
            "{rendered}"
        );
        assert!(rendered.contains("not found"), "{rendered}");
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
        };
        let (output, out) = rendering(OutputFormat::Json);
        let code = execute_with_context(
            &output,
            &api,
            "check_cpu",
            &[],
            None,
            Some(Explain {
                model: &model,
                host: "web01",
            }),
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        assert!(!out.borrow().contains("explanation"), "{}", out.borrow());
    }
}
