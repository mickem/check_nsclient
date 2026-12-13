# Checking with failure context

When a check does not come back OK, NSClient++ can record what the host
looked like at that moment: an entry in the failed-check log
(`GET /api/v2/failures`) and snapshots of the metrics and diagnostics
(`GET /api/v2/failures/{index}/context`). Three ways to use that from
`check_nsclient nsclient checks`:

```
# Print the check and its context to the console (add --json for one JSON document)
check_nsclient nsclient -p web01 checks execute-with-context check_cpu "warning=load > 80"

# Run the check as usual and keep the context in a file
check_nsclient nsclient -p web01 checks execute-nagios \
    --context-file /var/tmp/web01-cpu.json check_cpu "warning=load > 80"

# Run the check as usual, with a language model's explanation below its output
check_nsclient nsclient -p web01 checks execute-nagios --llm check_cpu "warning=load > 80"
```

`--context-file` and `--llm` work on both `execute` and `execute-nagios`, and
can be combined. Options go **before** the check name. Everything after the
name is passed to the check.

In every case the exit code is the check's own: `execute-nagios` and
`execute-with-context` return 0-3, and `execute` returns 0. A failed lookup
or model call never changes the state your monitoring system sees. When the
check is OK, nothing is looked up.

## Printing the context

`execute-with-context` starts with the check, printed the way
`execute-nagios` prints it. When the check failed, the text then shows the
failure (its number, when it happened, who ran it and the arguments that were
recorded), followed by the context exactly as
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
cannot hold this document, so `--csv` is refused before the check runs.

## Keeping the context in a file

With `--context-file FILE` (or `--context FILE`), `execute` and
`execute-nagios` print the check as they always do. When the check fails,
the document described above is written to `FILE`, with the check result as
that command returns it. If the check is OK, the file is not touched, so a
file left over from an earlier failure stays as it was. If the context cannot
be fetched, the reason goes to standard error and no file is written.

## Explaining the failure

With `--llm`, a failed check's output, the failure entry, the metrics and
diagnostics recorded with it, and the agent's inventory facts (if they can be
read) are sent to a language model, and its explanation is printed below the
check's own output. This is the same explanation `fleet explain` gives, with
the same prompt, answer format and redaction, but it runs from your machine and
needs no fleet server. Bare `--llm` uses the default model, and `--llm=ID`
picks another (see below).

`execute-nagios --llm` prints the result in Nagios plugin format:

```
WARNING: uptime: 1d 06:02h, boot: 2026-12-11 15:12:29 (local)|'uptime'=108132s;5000000;86400

Explanation: The host has been up for 1.25 days, which is below the 5000000s (about 58 days) warning threshold.

Likely causes:
  - The warning threshold is far above any normal uptime.

Suggested checks:
  - Check whether warning=uptime < 5000000 is the threshold you meant.

Explained by anthropic/claude-haiku-5-5 (confidence medium); check it against the evidence before acting on it.
```

### How the output fits the Nagios plugin format

A plugin's output is one line of status text, optionally followed by `|` and
performance data, and then any number of lines of *long output*:

```
STATUS TEXT|PERFDATA
LONG OUTPUT LINE 1
LONG OUTPUT LINE 2
```

Monitoring systems (Nagios, Icinga, Naemon) show the first line as the
service's status and keep the long output for the details view. With `--llm`:

* **The first line is the check's own**: its status and message, unchanged,
  so alerts, notifications and dashboards show the real error and not a
  model's reading of it.
* **All performance data is on the first line.** When a check returns
  several lines, the performance data of each one is joined onto the first
  line and its other messages follow without it. After the first line, a `|`
  starts performance data that runs to the end of the output, so a `|` on a
  later line would turn the text after it into performance data. Graphs keep
  working.
* **The explanation is long output**: the summary, the likely causes, what to
  check next, and which model wrote it. Each item is on one line, and a `|` in
  the model's text is replaced with `/`, so the model cannot add performance
  data or break the parsing.

`execute --llm` shows the table as usual, followed by the explanation, likely
causes, suggested checks and the model as extra rows. With `--csv`, both
commands add those as columns. With `--json` or `--yaml`, both print the
check result with an `explanation` field (summary, relevant evidence, likely
causes, suggested checks, confidence, provider and model). Together with
`--context-file`, the explanation is written to the file as well.

If the model could not be asked, the check is printed as it is, and the
reason goes to standard error (or to `explanation_error` in the document).

### Choosing a model

Store a model once with `check_nsclient llm login`. The first one stored is
the default, and `--llm=ID` picks another:

```
check_nsclient llm login claude --provider anthropic                 # Claude, key prompted for
check_nsclient llm login chatgpt --provider openai --model gpt-4o-mini
check_nsclient llm login local --provider ollama --model llama3.1   # no key, nothing leaves your network
check_nsclient llm list
check_nsclient nsclient -p web01 checks execute-nagios --llm=local check_cpu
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

### Limiting the cost

A monitoring system runs `--llm` for every failing service on every check
interval, so a flapping service or an outage across many hosts can add up to
a lot of paid model calls. `--daily-limit N` on `llm login` caps how many
requests a profile sends per day:

```
check_nsclient llm login claude --provider anthropic --daily-limit 200
```

* Every request sent counts, including ones that fail, since a provider may
  bill those too. An OK check is never sent and does not count.
* Once the limit is used up, no request is sent. The check is printed as
  usual, and the reason goes to standard error (or `explanation_error` in
  `--json`/`--yaml` output). The exit code is still the check's.
* The day is a UTC day: the count resets at 00:00 UTC.
* `check_nsclient llm list` shows how much of each profile's limit is used
  today.
* The counts are kept in `llm-usage.json`, next to the configuration file.
  The file is locked while a count is updated, so checks that run in
  parallel cannot together go over the limit. If the file cannot be read or
  written, no request is sent.
* The count belongs to the user running the command, because each user has
  their own configuration. Run `llm login` as the user your monitoring system
  runs checks as.
* The limit stays in force when `LLM_*` environment variables override the
  profile's provider, model or URL. Without a stored profile there is no
  limit.
* `llm login` replaces the whole profile, so give `--daily-limit` again when
  you change anything else about it. Without it the profile has no limit.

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
  checks (and the facts privilege for `--llm` to include the inventory).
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
