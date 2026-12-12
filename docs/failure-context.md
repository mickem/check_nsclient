# Checking with failure context

`check_nsclient nsclient checks execute-with-context` runs a check like
`execute-nagios` does. If the check does not come back OK, it also downloads
what the agent recorded with the failure: the entry from the failed-check log
(`GET /api/v2/failures`) and the metrics and diagnostics snapshots taken at
that moment (`GET /api/v2/failures/{index}/context`).

```
# Print the check and its context as text (add --json for one JSON document)
check_nsclient nsclient -p web01 checks execute-with-context check_cpu "warning=load > 80"

# Print the check in Nagios format and write the context to a file
check_nsclient nsclient -p web01 checks execute-with-context \
    --context-file /var/tmp/web01-cpu.json check_cpu "warning=load > 80"
```

Options for the command, such as `--context-file`, go **before** the check
name. Everything after the name is passed to the check.

## Output

Without `--context-file`, the default text output starts with the check,
printed the way `execute-nagios` prints it. When the check failed, the text
then shows the failure (its number, when it happened, who ran it and the
arguments that were recorded), followed by the context exactly as
[`failures context`](failures.md#what-the-host-looked-like) shows it: a
summary of the snapshots, the metrics at the time and one table per
diagnostics section. When a snapshot is missing, the text says why, for
example `No metrics captured (disabled)`. When the context could not be
fetched at all, it prints `No failure context:` followed by the reason.

With `--json` or `--yaml`, the command prints a single document: the check
result (`command`, `result`, `lines`, the same as `execute-nagios --json`).
When the check failed, the document also has `failure` (the log entry) and
`context` (the same document `failures context --json` prints). If the
context could not be fetched, `context_error` gives the reason instead. CSV
cannot hold this document, so `--csv` without `--context-file` is refused
before the check runs.

With `--context-file FILE`, the check is printed the way `execute-nagios`
prints it. When the check fails, the same document is written to `FILE`. If the
check is OK, the file is not touched, so a file left over from an earlier
failure stays as it was. If the context cannot be fetched, the reason goes to
standard error and no file is written.

In both modes the exit code is the check's own (0-3). A failed context lookup
never changes the state your monitoring system sees.

## Explaining the failure

Add `--explain` to have a language model explain the failure from its context.
This is the same explanation `fleet explain` gives, with the same prompt,
answer format and redaction, but it runs from your machine and needs no fleet
server:

```
check_nsclient nsclient -p web01 checks execute-with-context --explain check_cpu "warning=load > 80"
```

When the check fails, the command sends the check's output, the failure entry,
the metrics and diagnostics recorded with it, and the agent's inventory facts
(if they can be read) to the model. The text output ends with the explanation:
a summary, the relevant evidence, likely causes, suggested checks and how
confident the model is. With `--json` or `--yaml` it is added to the document
as `explanation`, with `--context-file` it is written to the file, and if the
model could not be asked, `explanation_error` (or `No explanation:` in text)
gives the reason. An OK check is never sent anywhere, and the exit code is
always the check's.

### Choosing a model

Store a model once with `check_nsclient llm login`. The first one stored is
the default, and `--llm ID` picks another:

```
check_nsclient llm login claude --provider anthropic                 # Claude, key prompted for
check_nsclient llm login chatgpt --provider openai --model gpt-4o-mini
check_nsclient llm login local --provider ollama --model llama3.1   # no key, nothing leaves your network
check_nsclient llm list
check_nsclient nsclient -p web01 checks execute-with-context --explain --llm local check_cpu
```

| Provider | Endpoint | Key | Default model |
|----------|----------|-----|---------------|
| `anthropic` (or `claude`) | `https://api.anthropic.com/v1/messages` | required | `claude-haiku-5-5` |
| `openai` (or `chatgpt`) | `https://api.openai.com/v1/chat/completions` | required | `gpt-4o-mini` |
| `ollama` | `http://127.0.0.1:11434/api/chat` | not needed | `llama3.1` |

`--url` points a profile at another endpoint: an Ollama on another host, or
anything that speaks the OpenAI Chat Completions API (Azure OpenAI, vLLM,
llama.cpp's server, an in-house gateway) with `--provider openai`. The key is
kept in the system keyring. `check_nsclient llm logout ID` removes a profile
and its key.

Without a stored profile, or to override one, set the same variables the fleet
server reads: `LLM_PROVIDER`, `LLM_MODEL`, `LLM_BASE_URL` and `LLM_API_KEY`.
Each one overrides the profile's value on its own. If `LLM_PROVIDER` names a
different provider than the profile, the profile's model, URL and key are not
used.

A model call can take tens of seconds, and longer with a local model on modest
hardware. It is given up after 120 seconds.

### What is sent

The model sees the check's output and arguments, the metrics snapshot, the
diagnostics tables (process and service names, event log messages, paths) and
the host's inventory. Values that look like credentials (`password=…`,
`token: …`, `Authorization: …`, PEM private keys) are masked first, but that
is a coarse filter, not a guarantee. Use `ollama` when the data must not leave
your network. The prompt treats everything from the host as untrusted data,
and the model has no tools, so the worst a crafted event log message can do
is mislead the explanation.

## Requirements on the agent

* NSClient++ with the failed-check log (on by default) and the
  `/api/v2/failures` routes.
* A REST user with `failures.list` in addition to the privileges for running
  checks (and the facts privilege for `--explain` to include the inventory).
* To get any snapshots, turn on capture under
  `[/settings/core/failed checks]`. Otherwise `context.state` is `disabled`:

```ini
[/settings/core/failed checks]
capture metrics = true
capture diagnostics = true
```

## How the failure is matched

Before the check runs, the command reads the newest index in the log. After
the check runs, it lists the entries for the check's command or alias that are
newer than that index and have the same status as the result. It picks the
top-level entry (`depth` 0) that the WEB server dispatched. A failure of the
same check that another transport, such as NRPE or the scheduler, ran at the
same moment is only used when there is no WEB server entry.
