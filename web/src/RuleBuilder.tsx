import { type FormEvent, useEffect, useRef, useState } from "react";
import {
  type SignalProposal,
  type SignalMode,
  type SignalRule,
  type SignalSeverity,
  approveProposal,
  createSignal,
  isUnsupported,
  previewSignal,
} from "./api";
import { type AlertMessage, CopyButton, Drawer, ErrorAlert, Field, Pill, errorText } from "./shared";
import { prettyJson } from "./format";
import { JUDGE_NOT_RUN, isBuiltInSignal, parseRuleJson, severityTone, signalNameProblem } from "./signals";
import {
  type Kind,
  type Rule,
  events,
  human,
  initial,
  kindOf,
  kinds,
  metrics,
  numeric,
  operations,
  operators,
  patternTest,
  sameRule,
  summary,
  syntax,
  thresholdTest,
  validateRule,
  withDefaults,
} from "./ruleData";

type Update = (patch: Rule) => void;
type Problems = Record<string, string>;

function TestSample({
  label,
  example,
  test,
}: {
  label: string;
  example: string;
  test: (sample: string) => boolean | null;
}) {
  const [sample, setSample] = useState(example);
  const matches = sample ? test(sample) : null;
  return (
    <div className="test-field">
      <Field label={label}>
        <input className="input mono" value={sample} onChange={(e) => setSample(e.target.value)} />
      </Field>
      <span role="status">
        {matches == null ? (
          "Check with Preview"
        ) : matches ? (
          <Pill tone="ok">Matches</Pill>
        ) : (
          <Pill>No match</Pill>
        )}
      </span>
    </div>
  );
}

function TimeLimit({
  label,
  ms,
  onChange,
  problem,
}: {
  label: string;
  ms: unknown;
  onChange: (v: unknown) => void;
  problem: string | undefined;
}) {
  const [seconds, setSeconds] = useState(false);
  const factor = seconds ? 1000 : 1;
  return (
    <div>
      <label className="check-row">
        <input
          type="checkbox"
          checked={ms != null}
          onChange={(e) => onChange(e.target.checked ? 5000 : undefined)}
        />
        {label}
      </label>
      {ms != null && (
        <div className="bar-group">
          <input
            className="input rule-number"
            aria-label={label}
            type="number"
            min="0"
            step={1 / factor}
            value={typeof ms === "number" ? ms / factor : ""}
            onChange={(e) =>
              onChange(e.target.value === "" ? "" : +(Number(e.target.value) * factor).toFixed(6))
            }
          />
          <select
            className="select"
            aria-label={label + " unit"}
            value={factor}
            onChange={(e) => setSeconds(e.target.value === "1000")}
          >
            <option value="1">milliseconds</option>
            <option value="1000">seconds</option>
          </select>
        </div>
      )}
      <ErrorAlert error={problem ?? null} />
    </div>
  );
}

function Limits({ rule, problems, update }: { rule: Rule; problems: Problems; update: Update }) {
  const r = withDefaults(rule);
  const whole = typeof r.paths === "string" && r.paths.startsWith("(?:^|/)");
  const text = (key: string) =>
    typeof r[key] === "string" || typeof r[key] === "number" ? String(r[key]) : "";
  function number(key: string, label: string, min: number, max?: number) {
    return (
      <Field label={label} hint={problems[key]}>
        <input
          className="input rule-number"
          type="number"
          step="1"
          min={min}
          max={max}
          value={text(key)}
          aria-invalid={!!problems[key]}
          onChange={(e) => update({ [key]: e.target.value === "" ? "" : Number(e.target.value) })}
        />
      </Field>
    );
  }
  function pattern(key: string, label: string, example: string, tryLabel: string, required = false) {
    return (
      <div className="rule-pattern">
        <Field
          label={label}
          hint={problems[key] ?? "Rust regex. Use | for alternatives or (?i) to ignore case."}
        >
          <input
            className="input mono"
            value={text(key)}
            spellCheck={false}
            aria-invalid={!!problems[key]}
            onChange={(e) => update({ [key]: e.target.value || (required ? "" : undefined) })}
          />
        </Field>
        {text(key) && (
          <TestSample label={tryLabel} example={example} test={(s) => patternTest(text(key), s)} />
        )}
      </div>
    );
  }
  switch (kindOf(r)) {
    case "retry_loop":
      return number("min_consecutive", "Consecutive failures with the same error", 2, 1000);
    case "secret_in_prompt":
      return (
        <>
          {number("min_redactions", "Masked secrets in the trace", 1)}
          <div className="bar-group">
            <button type="button" className="btn" onClick={() => update({ min_redactions: 1 })}>
              Any secret
            </button>
            <button type="button" className="btn" onClick={() => update({ min_redactions: 5 })}>
              Several (5)
            </button>
          </div>
          <span className="form-hint">
            Newer servers count different markers. Older servers may count the raw copy too.
          </span>
        </>
      );
    case "cache_thrash":
      return (
        <>
          {number("min_input_tokens", "Input tokens over (including cached tokens)", 0)}
          <Field
            label={`Cache share below ${+((typeof r.max_cache_ratio === "number" ? r.max_cache_ratio : 0) * 100).toFixed(5)}%`}
            hint={problems.max_cache_ratio}
          >
            <input
              type="range"
              min="0"
              max="100"
              step="0.1"
              value={(typeof r.max_cache_ratio === "number" ? r.max_cache_ratio : 0) * 100}
              onChange={(e) => update({ max_cache_ratio: Number(e.target.value) / 100 })}
            />
          </Field>
        </>
      );
    case "latency_spike":
      return (
        <>
          <TimeLimit
            label="Time to first token over"
            ms={r.max_ttft_ms}
            onChange={(v) => update({ max_ttft_ms: v })}
            problem={problems.max_ttft_ms}
          />
          <TimeLimit
            label="Span duration over"
            ms={r.max_duration_ms}
            onChange={(v) => update({ max_duration_ms: v })}
            problem={problems.max_duration_ms}
          />
          <span className="form-hint">Either limit can trigger a finding.</span>
        </>
      );
    case "scope_drift": {
      const pieces = text("paths").split("|").filter(Boolean);
      const prefix = whole ? "(?:^|/)" : "";
      const folders = ["migrations/", "auth/", "security/", "terraform/", "\\.env"];
      // The whole-folder expression contains a pipe. Treat it as a single prefix.
      const parts = whole
        ? text("paths")
            .split("|(?:^|/)")
            .map((s) => s.replace(/^\(\?:\^\|\/\)/, ""))
            .filter(Boolean)
        : pieces;
      const write = (xs: string[], p: string) => update({ paths: xs.map((x) => p + x).join("|") });
      return (
        <>
          <div className="bar-group">
            {folders.map((x) => (
              <button
                key={x}
                type="button"
                className="btn mono"
                aria-pressed={parts.includes(x)}
                onClick={() =>
                  write(parts.includes(x) ? parts.filter((y) => y !== x) : [...parts, x], prefix)
                }
              >
                {x.replace(/\\/g, "")}
              </button>
            ))}
          </div>
          <label className="check-row">
            <input
              type="checkbox"
              checked={whole}
              onChange={(e) => {
                write(parts, e.target.checked ? "(?:^|/)" : "");
              }}
            />
            Whole folder names only
          </label>
          {pattern("paths", "Path pattern", "src/auth/jwt.ts", "Try a file path", true)}
        </>
      );
    }
    case "event_match": {
      const chosen = Array.isArray(r.event_kinds) ? r.event_kinds : [];
      return (
        <>
          <span>Event kinds · leave empty for any</span>
          <div className="bar-group">
            {events.map((k) => (
              <button
                key={k}
                type="button"
                className="btn mono"
                aria-pressed={chosen.includes(k)}
                onClick={() =>
                  update({ event_kinds: chosen.includes(k) ? chosen.filter((v) => v !== k) : [...chosen, k] })
                }
              >
                {k}
              </button>
            ))}
          </div>
          <ErrorAlert error={problems.event_kinds ?? null} />
          {pattern("tool_name", "Tool name pattern (optional)", "bash", "Try a tool name")}
          <Field label="Tool status" hint={problems.tool_status}>
            <select
              className="select"
              value={text("tool_status")}
              onChange={(e) => update({ tool_status: e.target.value || undefined })}
            >
              <option value="">Any</option>
              <option value="error">Failed</option>
              <option value="ok">Completed successfully</option>
            </select>
          </Field>
          {pattern("text_pattern", "Text or error pattern (optional)", "command failed", "Try sample text")}
          {number("min_matches", "Minimum events matching all filters", 1, 1000)}
        </>
      );
    }
    case "trace_metric": {
      const metric = text("metric");
      const isNum = numeric.includes(metric);
      return (
        <>
          <div className="rule-grid">
            <Field label="Metric" hint={problems.metric}>
              <select
                className="select"
                value={metric}
                onChange={(e) => {
                  const m = e.target.value;
                  update({
                    metric: m,
                    op: numeric.includes(m) ? "gt" : "eq",
                    value: numeric.includes(m) ? 1 : "",
                  });
                }}
              >
                {metrics.map((m) => (
                  <option key={m} value={m}>
                    {human(m)}
                  </option>
                ))}
              </select>
            </Field>
            <Field label="Comparison" hint={problems.op}>
              <select className="select" value={text("op")} onChange={(e) => update({ op: e.target.value })}>
                {operations(metric).map((o) => (
                  <option key={o} value={o}>
                    {operators[o]}
                  </option>
                ))}
              </select>
            </Field>
          </div>
          <Field label={r.op === "matches" ? "Value (regex)" : "Threshold value"} hint={problems.value}>
            <input
              className="input"
              type={isNum ? "number" : "text"}
              step="any"
              min="0"
              value={text("value")}
              aria-invalid={!!problems.value}
              onChange={(e) =>
                update({ value: isNum && e.target.value !== "" ? Number(e.target.value) : e.target.value })
              }
            />
          </Field>
          <TestSample
            key={metric}
            label="Try a metric value"
            example={isNum ? "3.42" : "claude-code"}
            test={(s) => (problems.value ? null : thresholdTest(r, s))}
          />
          {pattern("repo_pattern", "Repository pattern (optional)", "acme/prod", "Try a repository")}
          <Field label="Harness (optional)" hint={problems.harness}>
            <input
              className="input"
              placeholder="claude-code"
              value={text("harness")}
              onChange={(e) => update({ harness: e.target.value || undefined })}
            />
          </Field>
        </>
      );
    }
    case "llm":
      return (
        <Field label="Judge prompt" hint={problems.prompt ?? JUDGE_NOT_RUN}>
          <textarea
            className="text-input"
            rows={5}
            value={text("prompt")}
            onChange={(e) => update({ prompt: e.target.value })}
          />
        </Field>
      );
  }
}

function Preview({
  rule,
  disabled,
  unsupported,
  onUnsupported,
}: {
  rule: Rule;
  disabled: boolean;
  unsupported: boolean;
  onUnsupported: () => void;
}) {
  const [result, setResult] = useState<Awaited<ReturnType<typeof previewSignal>> | null>(null);
  const [error, setError] = useState<AlertMessage | null>(null);
  const [running, setRunning] = useState(false);
  const request = useRef<AbortController | null>(null);
  useEffect(() => () => request.current?.abort(), []);
  async function run() {
    const controller = new AbortController();
    request.current = controller;
    setRunning(true);
    setError(null);
    try {
      setResult(await previewSignal(rule, controller.signal));
    } catch (err) {
      if (controller.signal.aborted) return;
      if (isUnsupported(err)) onUnsupported();
      else setError(errorText(err, "Preview failed."));
    } finally {
      setRunning(false);
    }
  }
  if (unsupported) return <p className="muted">This server supports Test rule after saving.</p>;
  return (
    <section>
      <div className="guide-line">
        <strong>Try it on recent traces</strong>
        <button type="button" className="btn" onClick={() => void run()} disabled={disabled || running}>
          {running ? "Scanning…" : result ? "Preview again" : "Preview"}
        </button>
      </div>
      <p className="muted">Scan up to 200 visible traces without saving.</p>
      <ErrorAlert error={error} />
      {result && (
        <div role="status">
          <Pill tone={result.matched_count ? "warn" : "ok"}>
            Matched {result.matched_count} of {result.sessions_scanned} recent traces
          </Pill>
          {result.matches.map((m) => (
            <div className="preview-match" key={m.session_uid}>
              <strong>{m.title || m.session_uid}</strong>
              <div className="muted">{m.reason}</div>
            </div>
          ))}
        </div>
      )}
    </section>
  );
}

function quote(text: string) {
  return "'" + text.replaceAll("'", "'\\''") + "'";
}

export function RuleBuilder({
  rules,
  startMode,
  proposal,
  onClose,
  onCreated,
}: {
  rules: readonly SignalRule[];
  startMode: SignalMode;
  proposal: SignalProposal | null;
  onClose: () => void;
  onCreated: (rule: SignalRule) => void;
}) {
  const [name, setName] = useState(proposal?.name ?? "");
  const [description, setDescription] = useState(proposal?.description ?? "");
  const [severity, setSeverity] = useState<SignalSeverity>(proposal?.severity ?? "medium");
  const [webhook, setWebhook] = useState("");
  const [enabled, setEnabled] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<AlertMessage | null>(null);
  const [unsupported, setUnsupported] = useState(false);
  const [json, setJson] = useState(() =>
    prettyJson(proposal?.rule_json ?? initial[startMode === "llm" ? "llm" : "retry_loop"]),
  );
  const parsed = parseRuleJson(json);
  const rule = parsed.ok ? parsed.value : {};
  const kind = kindOf(rule);
  const judge = kind === "llm";
  const mode = judge ? "llm" : "deterministic";
  const problems: Problems = parsed.ok ? validateRule(rule) : { kind: parsed.problem };
  if (proposal && proposal.mode !== mode) problems.kind = "Approval must keep the proposal’s original mode.";
  const ruleProblem = Object.values(problems)[0];
  const nameProblem = signalNameProblem(
    name,
    rules.map((r) => r.name),
  );
  const webhookProblem =
    webhook.trim() && !/^https?:\/\/\S+$/.test(webhook.trim())
      ? "Start the URL with https:// or http://."
      : null;
  const duplicate = rules.find((r) => {
    if (!r.enabled || r.mode !== mode) return false;
    const stored = parseRuleJson(prettyJson(r.rule_json));
    return stored.ok && sameRule(rule, stored.value);
  });
  const data = {
    name: name.trim(),
    description: description.trim(),
    rule_json: rule,
    severity,
    enabled: !judge && enabled,
    webhook_url: webhook.trim() || null,
  };
  const blocked = !!(ruleProblem || nameProblem || webhookProblem || busy);
  const endpoint = proposal
    ? `/v1/signals/proposals/${encodeURIComponent(proposal.proposal_id)}/approve`
    : "/v1/signals";
  const curl = `curl -sS ${window.location.origin}${endpoint} \\\n  -H "Authorization: Bearer $TAPEKEEP_TOKEN" \\\n  -H 'X-Tapekeep-Protocol: 1' \\\n  -H 'Content-Type: application/json' \\\n  --data ${quote(JSON.stringify(proposal ? data : { ...data, mode }))}`;
  const cli = `tapekeep signals preview --rule-json ${quote(JSON.stringify(rule))}`;
  async function submit(ev: FormEvent) {
    ev.preventDefault();
    if (blocked) return;
    setBusy(true);
    setError(null);
    try {
      onCreated(
        proposal ? await approveProposal(proposal.proposal_id, data) : await createSignal({ ...data, mode }),
      );
    } catch (err) {
      setError(errorText(err, proposal ? "Could not approve the proposal." : "Could not create the rule."));
    } finally {
      setBusy(false);
    }
  }
  return (
    <Drawer
      title={proposal ? "Review proposed rule" : "New signal rule"}
      sub={
        proposal
          ? proposal.rationale
          : judge
            ? JUDGE_NOT_RUN
            : "Runs locally on new spans with zero LLM calls"
      }
      onClose={onClose}
      footer={
        <>
          <ErrorAlert error={error} />
          <span className="builder-status">
            {ruleProblem || nameProblem || webhookProblem || "Ready to save"}
          </span>
          <button type="button" className="btn" onClick={onClose}>
            Cancel
          </button>
          <button type="submit" form="new-signal" className="btn btn-primary" disabled={blocked}>
            {busy
              ? "Saving…"
              : proposal
                ? data.enabled
                  ? "Approve & Enable"
                  : "Approve disabled"
                : "Create rule"}
          </button>
        </>
      }
    >
      <div className="rule-builder">
        <form id="new-signal" className="guide-steps" onSubmit={(ev) => void submit(ev)}>
          <section>
            <h2>
              <span>1</span> What should it catch?
            </h2>
            <div className="rule-grid" role="group" aria-label="What to detect">
              {(Object.keys(kinds) as Kind[]).map((k) => {
                const [title, what, example] = kinds[k];
                return (
                  <button
                    type="button"
                    key={k}
                    className="guide-card"
                    data-initial-focus={kind === k ? "" : undefined}
                    aria-pressed={kind === k}
                    disabled={!!proposal && (proposal.mode === "llm") !== (k === "llm")}
                    onClick={() => {
                      if (k !== kind) setJson(prettyJson(initial[k]));
                    }}
                  >
                    <strong>
                      {title} {k === "llm" && <Pill>Not run yet</Pill>}
                    </strong>
                    <span>{what}</span>
                    <small>{example}</small>
                  </button>
                );
              })}
            </div>
            {!judge && rules.some((r) => r.mode === "deterministic") && (
              <Field label="Start from a saved rule">
                <select
                  className="select"
                  value=""
                  onChange={(e) => {
                    const from = rules.find((r) => r.signal_id === e.target.value);
                    if (from) setJson(prettyJson(from.rule_json));
                  }}
                >
                  <option value="">Choose a template…</option>
                  {rules
                    .filter((r) => r.mode === "deterministic")
                    .map((r) => (
                      <option key={r.signal_id} value={r.signal_id}>
                        {r.name}
                      </option>
                    ))}
                </select>
              </Field>
            )}
          </section>
          <section>
            <h2>
              <span>2</span> {judge ? "What should the judge look for?" : "When should it fire?"}
            </h2>
            <ErrorAlert error={problems.kind ?? null} />
            {kind && (
              <Limits
                key={kind}
                rule={rule}
                problems={problems}
                update={(patch) => setJson(prettyJson({ ...rule, ...patch }))}
              />
            )}
            {duplicate && (
              <div className="notice notice-inline" role="note">
                Same as {isBuiltInSignal(duplicate.name) ? "built-in " : ""}rule {duplicate.name}, which
                already runs. Change a limit to catch something different.
              </div>
            )}
          </section>
          <section>
            <h2>
              <span>3</span> Name it
            </h2>
            <Field
              label="Name"
              hint={
                name && nameProblem
                  ? nameProblem
                  : "Use up to 64 lowercase letters, digits, dots or dashes. Start with a letter or digit."
              }
            >
              <input
                required
                className="input mono"
                value={name}
                aria-invalid={!!name && !!nameProblem}
                onChange={(e) => setName(e.target.value)}
                placeholder="slow-tests"
              />
            </Field>
            {kind && !name && (
              <div>
                Try{" "}
                <button className="btn mono" type="button" onClick={() => setName(kinds[kind][3])}>
                  {kinds[kind][3]}
                </button>
              </div>
            )}
            <div>Severity</div>
            <div className="guide-three" role="group" aria-label="Severity">
              {(["high", "medium", "info"] as const).map((v) => (
                <button
                  className="guide-card"
                  type="button"
                  key={v}
                  aria-pressed={severity === v}
                  onClick={() => setSeverity(v)}
                >
                  <Pill tone={severityTone(v)}>{v}</Pill>
                </button>
              ))}
            </div>
            <span className="form-hint">
              Severity changes the color and order of findings. No alerts are sent.
            </span>
            <Field label="Description (optional)">
              <input
                className="input"
                value={description}
                maxLength={1000}
                onChange={(e) => setDescription(e.target.value)}
                placeholder="What it catches, in one sentence"
              />
            </Field>
            <label className="check-row">
              <input
                type="checkbox"
                disabled={judge}
                checked={data.enabled}
                onChange={(e) => setEnabled(e.target.checked)}
              />
              Turn it on now
            </label>
            <details>
              <summary>Webhook</summary>
              <Field
                label="Webhook URL (optional)"
                hint={
                  webhookProblem ?? "Only owners and admins see this URL. Tapekeep does not post to it yet."
                }
              >
                <input
                  type="url"
                  maxLength={2000}
                  className="input"
                  value={webhook}
                  onChange={(e) => setWebhook(e.target.value)}
                  aria-invalid={!!webhookProblem}
                />
              </Field>
            </details>
          </section>
        </form>
        <aside className="guide-side" aria-label="Rule summary">
          <section>
            <h2>What this rule does</h2>
            <p aria-live="polite">
              {ruleProblem ||
                (judge ? (
                  summary(rule)
                ) : (
                  <>
                    Flag a trace as <Pill tone={severityTone(severity)}>{severity}</Pill> when {summary(rule)}
                    .
                  </>
                ))}
            </p>
            <p className="muted">
              {judge
                ? JUDGE_NOT_RUN
                : enabled
                  ? "Checks incoming spans. Use Backfill existing traces to check older traces."
                  : "Saved disabled. Enable the rule to check incoming spans."}
            </p>
          </section>
          {!judge && (
            <Preview
              key={json}
              rule={rule}
              disabled={!!ruleProblem}
              unsupported={unsupported}
              onUnsupported={() => setUnsupported(true)}
            />
          )}
          <details className="guide-syntax">
            <summary>Rule JSON &amp; syntax</summary>
            <div className="guide-line">
              <label htmlFor="rule-json">Rule JSON</label>
              <CopyButton text={json} label="Copy JSON" />
            </div>
            <textarea
              id="rule-json"
              className="code-input"
              rows={8}
              value={json}
              spellCheck={false}
              aria-invalid={!!ruleProblem}
              onChange={(e) => setJson(e.target.value)}
            />
            <ErrorAlert error={ruleProblem ?? null} />
            <h2>Syntax guide</h2>
            <p>
              Use a kind and its keys only. Event matches need at least one filter. Local testers use RE2.
              Preview checks Rust regex syntax on the server.
            </p>
            <table>
              <thead>
                <tr>
                  <th>Kind / key</th>
                  <th>Range and default</th>
                </tr>
              </thead>
              {(Object.keys(syntax) as Kind[]).map((k) => (
                <tbody key={k}>
                  <tr>
                    <th colSpan={2}>{k === "llm" ? "llm · no kind" : `kind = ${k}`}</th>
                  </tr>
                  {Object.entries(syntax[k]).map(([key, value]) => (
                    <tr key={key}>
                      <td>
                        <code>{key}</code>
                      </td>
                      <td>{value}</td>
                    </tr>
                  ))}
                </tbody>
              ))}
            </table>
            {!judge && !ruleProblem && (
              <>
                <h2>Preview from the CLI</h2>
                <pre>{cli}</pre>
                <CopyButton text={cli} label="Copy CLI command" />
              </>
            )}
            {!blocked && (
              <>
                <h2>{proposal ? "Approve" : "Create"} over the API</h2>
                <pre>{curl}</pre>
                <CopyButton text={curl} label="Copy curl command" />
              </>
            )}
          </details>
        </aside>
      </div>
    </Drawer>
  );
}
