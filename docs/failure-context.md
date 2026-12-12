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

## Requirements on the agent

* NSClient++ with the failed-check log (on by default) and the
  `/api/v2/failures` routes.
* A REST user with `failures.list` in addition to the privileges for running
  checks.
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
