# Prompt caching on stateless HTTP

The system prompt and ordered tool definitions are an immutable session head. Do not
put timestamps, run IDs, remaining budgets, or per-round state there. Conversation
content is appended after that head. Changing cwd, shell enablement, configured tool
budget, reasoning notes, or tool definitions deliberately invalidates the head. The
compiled `prompt_cache` test compares actual serialized HTTP substrings across two
rounds and two process-per-turn invocations, with mutation and tool-order controls.
The session saves the outgoing request prefix as immutable segments with per-branch deltas. On a later process invocation, the selected branch reuses its saved prefix and adds only the new suffix when the request identity still matches. If no saved prefix applies, the agent reconstructs requests from selected branch history, reading rounds from the round archive on demand. The saved prefix preserves the request and cache epoch chosen for that branch; it is not a separate epoch-summary prompt API.

## Settings

`ephemeralSettings.prompt-caching` defaults to enabled. `off` disables explicit
breakpoints/routing; it does not prohibit a provider's implicit caching. Anthropic
accepts only `off` or absence, marking the last tool and system block with ephemeral
cache control. Its default TTL is five minutes. No changing transcript is marked.
OpenAI Chat and Codex accept `off`, `1h`, `24h`, or absence; these enable/disable
session routing, not a TTL promise. Public OpenAI Responses retains its existing
24-hour retention request when enabled. All OpenAI paths use the session label as
`prompt_cache_key`, not as response continuation. Chat's session-owned routing field
takes precedence over a same-named arbitrary model parameter, including when off.
Never use secrets in session labels. Concurrent independent sessions should use
different labels. The default label is `default`, not a generated unique identity.

## Observations

Accounting remains active at every successful provider completion, independent of
cache settings. Explicit `--cache-observations PATH` writes two JSON lines per
completion to a **new private regular file**, separate from stdout and stderr:

```sh
llxprt-code-rs --profile my-profile --session demo --emit all \
  --cache-observations cache.jsonl -p 'inspect' 2>transcript.jsonl
```

Default observation output is off; default stderr is quiet. `--emit` owns only
selected transcript JSONL. There is no cache stderr mode, implicit logging destination,
or environment alias. Usage is still parsed and accounted in memory without this flag;
the latest call and cumulative snapshot are available on the backend interface.
`prompt-caching` configures provider routing/breakpoints, **not** observation output.

The sink is create-only, mode 0600, and retains its descriptor and parent. Existing
files, final symlinks, FIFOs, directories and stdout/stderr descriptor paths are
rejected without truncation. Two diagnostic owners or external redirection targeting
the same existing file fail explicitly (`cache-output-open`, config exit 3); no
stream mixing or silent drop. Parents must already exist. Cache destinations are also forbidden anywhere under the
resolved configuration home's **whole `code-rs-sessions` namespace**, including
currently absent snapshot/temp/lock paths, other sessions and context children.
The namespace root itself is reserved before creation. Preflight compares retained
directory identities/ancestry (so supported parent aliases and `..` cannot bypass
ownership), then creates through that same output-parent descriptor. Ownership
rejection is a value-free `cache-output-open` configuration error before profile,
provider or session side effects; no unsafe output is created then removed. This
cache boundary does not redesign existing memory-profile behavior. A write/sync failure
terminally fails the turn (`cache-output-write`, turn exit 6); it never replays the
completed provider request. Each published pair is synced. A failed pair can leave
a partial JSONL tail; a terminal failure is not represented as successful telemetry.
Errors carry only stage/OS kind, never paths, provider payloads or secrets.
Read-only `transcript` refuses this runtime-only flag; it never opens the sink.

Records contain only bounded numeric counters and fixed labels, not request/tool
text, credentials, provider hosts or session identifiers:


* `prompt_cache_call`: call ordinal, raw reported input, cached-read input, cache
  creation input, uncached input, total input, and denominator convention.
* `prompt_cache_run`: cumulative completed calls, measured calls, measured total and
  cached input, `aggregate_valid`, and token-weighted `hit_ratio` for this process invocation. The last
  line is the run aggregate, including completed calls before a later failure.

OpenAI reports input inclusive of cache reads. Uncached input is input minus reads.
Anthropic reports input excluding both cache reads and creation. Total input is the
sum of all three; uncached input includes creation. Creation is separately exposed
because it has a different price. No currency savings are inferred.

Missing provider counters remain JSON null, not zero, including absent Anthropic
input usage. Inconsistent external counters (reads exceeding inclusive input, or
an overflowing per-call sum) preserve the raw values but omit invalid derived
values and do not enter the ratio. A call enters the ratio only
when its total denominator and cached-read count are known. A zero-token denominator
produces null ratio. These totals and the ratio cover only `measured_calls`, not
unmeasured completions; `calls` also includes completions with missing or invalid usage.
Cross-call overflow makes the affected aggregate counter permanently null and sets
`aggregate_valid` to false, with a null ratio thereafter. Other representable totals
and coverage counts remain exact; raw per-call counters are preserved. An overflowing
call count or measured-call count likewise becomes null and invalidates the ratio.
`aggregate_valid` means the measured subset can be represented, not that every call
was measured (nor that a zero denominator has a ratio). Cache-off calls can still report implicit hits. Failed transports
have no completion usage and do not enter the aggregate. These numbers describe
provider-reported tokens, not a local tokenizer estimate or a request-flag prediction.
Matched enabled/disabled measurements should report missing usage or no benefit as
observations, not claim latency or cost savings without evidence.
