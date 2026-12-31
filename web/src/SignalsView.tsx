import { ColHelp } from "./ColHelp";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  type SignalMode,
  type SignalRule,
  type SignalProposal,
  type SignalTestResult,
  backfillSignals,
  deleteSignal,
  fetchSignals,
  isUnreachable,
  isUnsupported,
  testSignal,
  updateSignal,
} from "./api";
import { RuleBuilder } from "./RuleBuilder";
import { Proposals } from "./Proposals";
import { initial } from "./ruleData";
import {
  type LiveFeed,
  Modal,
  PageHead,
  Pill,
  type ShowToast,
  UnsupportedNotice,
  type ActionError,
  type AlertMessage,
  ErrorAlert,
  errorText,
  useReconnect,
} from "./shared";
import {
  JUDGE_NOT_RUN,
  SPARK_H,
  SPARK_W,
  hitsBadge,
  isBuiltInSignal,
  isJudgeRule,
  ruleExpression,
  severityTone,
  sparkBars,
  sparkDayLabel,
} from "./signals";

function Sparkline({ rule }: { readonly rule: SignalRule }) {
  const bars = sparkBars(rule.daily_7d, rule.severity);
  if (bars.length === 0) return <div className="spark spark-empty">no daily history yet</div>;
  return (
    <svg
      className="spark"
      viewBox={`0 0 ${SPARK_W} ${SPARK_H}`}
      preserveAspectRatio="none"
      role="img"
      aria-label={`${rule.name} hits per 24 hours, oldest first: ${bars.map((b) => b.value).join(", ")}`}
    >
      {bars.map((bar, at) => (
        <rect
          key={at}
          className={bar.hot ? "spark-bar spark-hot" : "spark-bar"}
          x={bar.x}
          y={bar.y}
          width={bar.width}
          height={bar.height}
        >
          <title>{`${sparkDayLabel(at, bars.length)}: ${bar.value} hit${bar.value === 1 ? "" : "s"}`}</title>
        </rect>
      ))}
    </svg>
  );
}

function webhookHost(url: string): string {
  try {
    return new URL(url).host;
  } catch {
    return "webhook";
  }
}

function SignalCard({
  rule,
  canManage,
  busy,
  error,
  onToggle,
  onTest,
  onViewTraces,
  onDelete,
}: {
  readonly rule: SignalRule;
  readonly canManage: boolean;
  readonly busy: boolean;
  readonly error: AlertMessage | null;
  readonly onToggle: (rule: SignalRule) => void;
  readonly onTest: (rule: SignalRule) => void;
  readonly onViewTraces: (name: string) => void;
  readonly onDelete: (rule: SignalRule) => void;
}) {
  const [confirming, setConfirming] = useState(false);
  const badge = hitsBadge(rule);
  const judge = isJudgeRule(rule);
  const tone = severityTone(rule.severity);
  const cls = ["signal-card", `signal-${tone}`, rule.enabled ? "" : "signal-off"].filter(Boolean).join(" ");
  return (
    <article className={cls} aria-label={`Signal ${rule.name}`}>
      <div className="signal-top">
        <strong className="signal-name" title={rule.name}>
          {rule.name}
        </strong>
        <div className="pill-row">
          {judge ? (
            <Pill tone="purple" title={JUDGE_NOT_RUN}>Optional BYO LLM</Pill>
          ) : (
            <Pill tone="ok" title="This rule runs locally without calling a language model.">0-LLM</Pill>
          )}
          <Pill tone={badge.tone}>
            <ColHelp label={badge.text} tip="Recent matches for this rule. The chart shows daily hits, oldest first." />
          </Pill>
        </div>
      </div>
      <div className="signal-desc">{rule.description || "No description."}</div>
      <pre className="signal-rule" tabIndex={0}>
        {ruleExpression(rule)}
      </pre>
      <Sparkline rule={rule} />
      <div className="signal-foot">
        <span className="signal-meta">
          <button
            type="button"
            role="switch"
            className="switch"
            aria-checked={rule.enabled}
            aria-label={`${rule.name} enabled`}
            disabled={!canManage || busy || (judge && !rule.enabled)}
            title={
              judge && !rule.enabled
                ? JUDGE_NOT_RUN
                : canManage
                  ? rule.enabled
                    ? "Disable this rule"
                    : "Enable this rule"
                  : "Only an owner or admin can turn rules on or off"
            }
            onClick={() => onToggle(rule)}
          >
            <span className="switch-knob" />
          </button>
          <span>
            {rule.severity} ·{" "}
            {rule.hits_7d.toLocaleString()} hit{rule.hits_7d === 1 ? "" : "s"} / 7d
            {rule.webhook_url ? (
              <span title="Saved with the rule. This tapekeepd does not post hits to it.">
                {" "}
                · webhook saved: {webhookHost(rule.webhook_url)}
              </span>
            ) : null}
          </span>
        </span>
        <span className="bar-group">
          {canManage && !isBuiltInSignal(rule.name) ? (
            confirming ? (
              <>
                <button type="button" className="btn" onClick={() => setConfirming(false)}>
                  Keep
                </button>
                <button type="button" className="btn btn-danger" onClick={() => onDelete(rule)}>
                  Delete for good
                </button>
              </>
            ) : (
              <button
                type="button"
                className="btn"
                aria-label={`Delete rule ${rule.name}`}
                onClick={() => setConfirming(true)}
              >
                Delete
              </button>
            )
          ) : null}
          {confirming ? null : (
            <>
              {judge ? null : (
                <button type="button" className="btn" onClick={() => onTest(rule)}>
                  Test rule
                </button>
              )}
              <button type="button" className="btn" onClick={() => onViewTraces(rule.name)}>
                View traces →
              </button>
            </>
          )}
        </span>
      </div>
      <ErrorAlert error={error} />
    </article>
  );
}

interface TestRun {
  readonly rule: SignalRule;
  readonly result: SignalTestResult | null;
  readonly error: AlertMessage | null;
}

function TestRuleModal({
  run,
  onClose,
  onOpenSession,
}: {
  readonly run: TestRun;
  readonly onClose: () => void;
  readonly onOpenSession: (uid: string) => void;
}) {
  const { rule, result, error } = run;
  return (
    <Modal
      title={`Test rule · ${rule.name}`}
      sub="Dry run against your recent sessions. Nothing is saved and no alert is sent."
      onClose={onClose}
    >
      <pre className="signal-rule">{ruleExpression(rule)}</pre>
      {error ? (
        <ErrorAlert error={error} />
      ) : !result ? (
        <div className="empty-state">Evaluating the rule...</div>
      ) : (
        <>
          <div className="test-summary">
            <Pill tone={result.matched_count > 0 ? severityTone(rule.severity) : "ok"}>
              {result.matched_count.toLocaleString()} matched
            </Pill>
            <span className="muted">
              of {result.sessions_scanned.toLocaleString()} recent session
              {result.sessions_scanned === 1 ? "" : "s"} scanned
            </span>
          </div>
          {result.matches.length === 0 ? (
            <div className="empty-state">No recent session trips this rule.</div>
          ) : (
            <ul className="match-list">
              {result.matches.map((match) => (
                <li key={match.session_uid} className="match-item">
                  <div className="match-text">
                    <strong>{match.title || match.session_uid}</strong>
                    <span>{match.reason}</span>
                  </div>
                  <button type="button" className="btn" onClick={() => onOpenSession(match.session_uid)}>
                    Open trace
                  </button>
                </li>
              ))}
            </ul>
          )}
        </>
      )}
    </Modal>
  );
}

export function SignalsView({
  canManage,
  live,
  onViewTraces,
  onOpenSession,
  onChanged,
  showToast,
}: {
  readonly canManage: boolean;
  readonly live: LiveFeed;
  readonly onViewTraces: (name: string) => void;
  readonly onOpenSession: (uid: string) => void;
  readonly onChanged: (rules: ReadonlyArray<SignalRule>) => void;
  readonly showToast: ShowToast;
}) {
  const [rules, setRules] = useState<ReadonlyArray<SignalRule> | null>(null);
  const [unsupported, setUnsupported] = useState(false);
  const [error, setError] = useState<AlertMessage | null>(null);
  const [offline, setOffline] = useState(false);
  const [ruleError, setRuleError] = useState<ActionError | null>(null);
  const [backfillError, setBackfillError] = useState<AlertMessage | null>(null);
  const [backfilling, setBackfilling] = useState(false);
  const [backfillNotice, setBackfillNotice] = useState<string | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [proposal, setProposal] = useState<SignalProposal | null>(null);
  const [revision, setRevision] = useState(0);
  const [drawer, setDrawer] = useState<SignalMode | null>(null);
  const [testRun, setTestRun] = useState<TestRun | null>(null);
  const changed = useRef(onChanged);
  useEffect(() => {
    changed.current = onChanged;
  });

  const load = useCallback(async () => {
    try {
      const list = await fetchSignals();
      setRules(list);
      changed.current(list);
      setError(null);
      setOffline(false);
      setUnsupported(false);
    } catch (err) {
      if (isUnsupported(err)) {
        setUnsupported(true);
        return;
      }
      setError(errorText(err, "Failed to load signals."));
      setOffline(isUnreachable(err));
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);
  const reconnect = useCallback(() => void load(), [load]);
  useReconnect(offline, setOffline, reconnect);

  useEffect(() => {
    let timer = 0;
    const off = live.subscribe((event) => {
      if (event.type !== "signal_hit" && event.type !== "poll") return;
      if (timer === 0) {
        timer = window.setTimeout(() => {
          timer = 0;
          void load();
        }, 1200);
      }
    });
    return () => {
      off();
      window.clearTimeout(timer);
    };
  }, [live, load]);

  const replace = (next: SignalRule) => {
    const list = (rules ?? []).map((r) => (r.signal_id === next.signal_id ? next : r));
    setRules(list);
    changed.current(list);
  };

  const backfill = async () => {
    setBackfilling(true);
    setBackfillNotice(null);
    setBackfillError(null);
    try {
      const result = await backfillSignals();
      const count = (n: number, noun: string) => `${n.toLocaleString()} ${noun}${n === 1 ? "" : "s"}`;
      setBackfillNotice(
        `Scanned ${count(result.sessions_scanned, "trace")} across ${count(result.rules_evaluated, "rule")}` +
        ` · ${count(result.hits_added, "new hit")} · ${count(result.costs_estimated, "cost")} estimated`,
      );
      await load();
    } catch (err) {
      setBackfillError(isUnsupported(err)
        ? "Upgrade tapekeepd to backfill existing traces."
        : errorText(err, "Could not backfill existing traces."));
    } finally {
      setBackfilling(false);
    }
  };

  const toggle = async (rule: SignalRule) => {
    setBusyId(rule.signal_id);
    setRuleError(null);
    try {
      const saved = await updateSignal(rule.signal_id, { enabled: !rule.enabled });
      // why: a PATCH answer may leave the counters out, and the card must keep the ones it has
      replace({ ...rule, ...saved, hits_24h: rule.hits_24h, hits_7d: rule.hits_7d, daily_7d: rule.daily_7d });
      showToast(`${rule.name} ${saved.enabled ? "enabled" : "disabled"}`);
    } catch (err) {
      setRuleError({ id: rule.signal_id, message: errorText(err, "The rule was not changed.") });
    } finally {
      setBusyId(null);
    }
  };

  const remove = async (rule: SignalRule) => {
    setRuleError(null);
    try {
      await deleteSignal(rule.signal_id);
      showToast(`Deleted rule ${rule.name}`);
      await load();
    } catch (err) {
      setRuleError({ id: rule.signal_id, message: errorText(err, "The rule was not deleted.") });
    }
  };

  const test = (rule: SignalRule) => {
    setTestRun({ rule, result: null, error: null });
    testSignal(rule.signal_id)
      .then((result) =>
        setTestRun((cur) =>
          cur?.rule.signal_id === rule.signal_id
            ? { rule, result: { ...result, matches: result.matches ?? [] }, error: null }
            : cur,
        ),
      )
      .catch((err) =>
        setTestRun((cur) =>
          cur?.rule.signal_id === rule.signal_id
            ? { rule, result: null, error: errorText(err, "The dry run failed.") }
            : cur,
        ),
      );
  };

  const totals = useMemo(() => {
    const list = rules ?? [];
    return {
      rules: list.length,
      enabled: list.filter((r) => r.enabled).length,
      hits24: list.reduce((sum, r) => sum + r.hits_24h, 0),
      hits7: list.reduce((sum, r) => sum + r.hits_7d, 0),
    };
  }, [rules]);
  const hasJudge = (rules ?? []).some(isJudgeRule);

  return (
    <div className="page-wrap">
      <PageHead
        title="Signals: Automated Behavioral & Cost Detectors"
        aside={
          !unsupported ? (
            <div className="bar-group">
              <button
                type="button"
                className="btn"
                disabled={backfilling || rules === null}
                aria-busy={backfilling}
                title="Check up to 2,000 recent traces against enabled deterministic rules and estimate missing costs."
                onClick={() => void backfill()}
              >
                {backfilling ? <span className="backfill-spinner" aria-hidden="true" /> : null}
                Backfill existing traces
              </button>
              {canManage ? (
                <button type="button" className="btn btn-primary" onClick={() => setDrawer("deterministic")}>
                  + New Signal Rule
                </button>
              ) : (
                <Pill title="Only an owner or admin can create, change or delete rules">Read-only rules</Pill>
              )}
            </div>
          ) : null
        }
      >
        Behavioral monitoring built into <code>tapekeepd</code>. Deterministic rules run locally on
        every ingested trace with <strong>zero LLM calls</strong>. LLM-judge rules can be saved,
        but nothing runs them yet.
      </PageHead>

      {unsupported ? (
        <UnsupportedNotice feature="Signals" endpoint="/v1/signals" />
      ) : (
        <>
          <ErrorAlert error={error} />
          <ErrorAlert error={backfillError} />
          {backfillNotice ? (
            <div className="backfill-notice" role="status">
              <span>{backfillNotice}</span>
              <button type="button" className="btn" onClick={() => setBackfillNotice(null)}>
                Dismiss
              </button>
            </div>
          ) : null}
          {rules === null ? (
            error ? null : (
              <div className="empty-state">Loading signal rules...</div>
            )
          ) : (
            <>
              <Proposals canManage={canManage} live={live} revision={revision}
                onOpenSession={onOpenSession}
                onEdit={p => { setProposal(p); setDrawer(p.mode); }}
                onReviewed={message => { showToast(message); setRevision(n => n + 1); void load(); }}
              />
              <div className="stat-strip" aria-label="Signal totals">
                <div className="sum-cell">
                  <ColHelp label="Rules" tip="All saved signal rules, including disabled rules." />
                  <strong>{totals.rules}</strong>
                </div>
                <div className="sum-cell">
                  <ColHelp label="Enabled" tip="Rules currently checking incoming traces." />
                  <strong>{totals.enabled}</strong>
                </div>
                <div className="sum-cell">
                  <ColHelp label="Hits / 24h" tip="Matches recorded across all rules in the past 24 hours. A trace can match several rules." />
                  <strong className={totals.hits24 > 0 ? "sum-err" : undefined}>
                    {totals.hits24.toLocaleString()}
                  </strong>
                </div>
                <div className="sum-cell">
                  <ColHelp label="Hits / 7d" tip="Matches recorded across all rules in the past seven days." />
                  <strong>{totals.hits7.toLocaleString()}</strong>
                </div>
              </div>
              <div className="card-grid">
                {rules.map((rule) => (
                  <SignalCard
                    key={rule.signal_id}
                    rule={rule}
                    canManage={canManage}
                    busy={busyId === rule.signal_id}
                    error={ruleError?.id === rule.signal_id ? ruleError.message : null}
                    onToggle={(r) => void toggle(r)}
                    onTest={test}
                    onViewTraces={onViewTraces}
                    onDelete={(r) => void remove(r)}
                  />
                ))}
                {hasJudge ? null : (
                  <article className="signal-card signal-judge" aria-label="Optional LLM judge">
                    <div className="signal-top">
                      <strong className="signal-name">llm-judge</strong>
                      <div className="pill-row">
                        <Pill tone="purple">Optional BYO LLM</Pill>
                        <Pill>Stored, not run</Pill>
                      </div>
                    </div>
                    <div className="signal-desc">
                      A plain-English semantic judge. You can save its prompt as a rule now; no part
                      of Tapekeep runs judge rules yet. No judge rule exists.
                    </div>
                    <pre className="signal-rule">{`prompt: ${JSON.stringify(initial.llm.prompt)}`}</pre>
                    <div className="signal-foot">
                      <span className="signal-meta">Stays off · sends nothing to any model</span>
                      {canManage ? (
                        <button type="button" className="btn" onClick={() => setDrawer("llm")}>
                          Save a prompt
                        </button>
                      ) : null}
                    </div>
                  </article>
                )}
              </div>
            </>
          )}
        </>
      )}

      {drawer && rules ? (
        <RuleBuilder
          proposal={proposal}
          rules={rules}
          startMode={drawer}
          onClose={() => { setDrawer(null); setProposal(null); }}
          onCreated={(rule) => {
            setDrawer(null);
            setProposal(null);
            setRevision(n => n + 1);
            showToast(`${proposal ? "Approved" : "Created"} rule ${rule.name}`);
            void load();
          }}
        />
      ) : null}
      {testRun ? (
        <TestRuleModal run={testRun} onClose={() => setTestRun(null)} onOpenSession={onOpenSession} />
      ) : null}
    </div>
  );
}
