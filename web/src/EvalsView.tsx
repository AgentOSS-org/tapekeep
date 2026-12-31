import { ColHelp } from "./ColHelp";
import { type FormEvent, useCallback, useEffect, useMemo, useState } from "react";
import {
  type DatasetItem,
  type DatasetSummary,
  type EvalCaseResult,
  type EvalCompare,
  type EvalCompareCase,
  type EvalRunDetail,
  type EvalRunSummary,
  DATASET_ITEMS_PER_REQUEST,
  compareEvalRuns,
  createDataset,
  deleteDatasetItem,
  fetchDatasetItems,
  fetchDatasets,
  fetchEvalRun,
  fetchEvalRuns,
  isAbort,
  isUnreachable,
  isUnsupported,
} from "./api";
import {
  datasetNameProblem,
  defaultRunPair,
  delta,
  deltaTone,
  evalCliCommand,
  formatMsDelta,
  formatUsdDelta,
  resultLabel,
  runLabel,
  sortCases,
  statusBadge,
  summarizeCompare,
} from "./evals";
import {
  type Tone,
  formatDurationMs,
  formatPct,
  formatUsd,
  formatUtc,
  isNumber,
  prettyJson,
  shortUid,
} from "./format";
import {
  CommandBar,
  Drawer,
  Field,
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

function passTone(rate: number | null): Tone {
  if (!isNumber(rate)) return "plain";
  if (rate >= 0.9) return "ok";
  return rate >= 0.7 ? "warn" : "danger";
}

const DELTA_PILL: Readonly<Record<"good" | "bad" | "flat", Tone>> = {
  good: "ok",
  bad: "danger",
  flat: "cobalt",
};

function NewDatasetDrawer({
  taken,
  onClose,
  onCreated,
}: {
  readonly taken: ReadonlyArray<string>;
  readonly onClose: () => void;
  readonly onCreated: (dataset: DatasetSummary) => void;
}) {
  const [name, setName] = useState("");
  const [description, setDescription] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<AlertMessage | null>(null);
  const problem = datasetNameProblem(name, taken);

  const submit = async (ev: FormEvent) => {
    ev.preventDefault();
    if (problem) return;
    setBusy(true);
    setError(null);
    try {
      onCreated(await createDataset(name.trim(), description.trim()));
    } catch (err) {
      setError(errorText(err, "The dataset was not created."));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Drawer
      title="New dataset"
      sub="A named set of eval cases, promoted from real traces"
      onClose={onClose}
      footer={
        <>
          <ErrorAlert error={error} />
          <button type="button" className="btn" onClick={onClose}>
            Cancel
          </button>
          <button
            type="submit"
            form="new-dataset"
            className="btn btn-primary"
            disabled={busy || !!problem}
          >
            {busy ? "Creating..." : "Create dataset"}
          </button>
        </>
      }
    >
      <form id="new-dataset" className="form-stack" onSubmit={(ev) => void submit(ev)}>
        <Field
          label="Name"
          hint={name && problem ? problem : "Use up to 120 characters. Avoid slashes and the reserved prefix ds_."}
        >
          <input
            className="input"
            value={name}
            onChange={(e) => setName(e.target.value)}
            placeholder="auth-bugfixes-v2"
            aria-invalid={!!name && !!problem}
            required
          />
        </Field>
        <Field label="Description (optional)">
          <textarea
            className="text-input"
            rows={3}
            maxLength={2000}
            value={description}
            onChange={(e) => setDescription(e.target.value)}
            placeholder="Where the cases come from and what a pass means"
          />
        </Field>
        <strong>Build your first case</strong>
        <span>Open a trace and choose <strong>+ Add to Dataset</strong> to preview the redacted input and expected answer.</span>
        {!problem && <>
          <strong>Replay from the CLI</strong>
          <span className="form-hint">Replace the example script with your own evaluator.</span>
          <CommandBar command={evalCliCommand(name.trim(), null)} label="Run dataset" />
        </>}
      </form>
    </Drawer>
  );
}

function CasesPanel({
  dataset,
  onOpenSession,
  onChanged,
  showToast,
}: {
  readonly dataset: DatasetSummary;
  readonly onOpenSession: (uid: string) => void;
  readonly onChanged: () => void;
  readonly showToast: ShowToast;
}) {
  const [items, setItems] = useState<ReadonlyArray<DatasetItem> | null>(null);
  const [error, setError] = useState<AlertMessage | null>(null);
  const [removeError, setRemoveError] = useState<ActionError | null>(null);
  const [moreError, setMoreError] = useState<AlertMessage | null>(null);
  const [confirming, setConfirming] = useState<string | null>(null);
  const [hasMore, setHasMore] = useState(false);
  const [loadingMore, setLoadingMore] = useState(false);

  useEffect(() => {
    const request = new AbortController();
    setItems(null);
    setError(null);
    setHasMore(false);
    setLoadingMore(false);
    fetchDatasetItems(dataset.dataset_id, null, request.signal)
      .then((page) => {
        setItems(page);
        setHasMore(page.length === DATASET_ITEMS_PER_REQUEST);
      })
      .catch((err) => {
        if (!request.signal.aborted && !isAbort(err)) setError(errorText(err, "Failed to load cases."));
      });
    return () => request.abort();
  }, [dataset.dataset_id]);

  const loadMore = async () => {
    const last = items?.at(-1)?.item_uid;
    if (!last || loadingMore) return;
    setMoreError(null);
    setLoadingMore(true);
    try {
      const page = await fetchDatasetItems(dataset.dataset_id, last);
      // why: a case removed while the page was on its way must not make one already listed appear twice
      setItems((known) => {
        const listed = new Set((known ?? []).map((i) => i.item_uid));
        return [...(known ?? []), ...page.filter((i) => !listed.has(i.item_uid))];
      });
      setHasMore(page.length === DATASET_ITEMS_PER_REQUEST);
    } catch (err) {
      setMoreError(errorText(err, "Failed to load more cases."));
    } finally {
      setLoadingMore(false);
    }
  };

  const remove = async (item: DatasetItem) => {
    setConfirming(null);
    setRemoveError(null);
    try {
      await deleteDatasetItem(dataset.dataset_id, item.item_uid);
      setItems((known) => (known ?? []).filter((i) => i.item_uid !== item.item_uid));
      showToast(`Removed case ${item.item_uid} from ${dataset.name}`);
      onChanged();
    } catch (err) {
      setRemoveError({ id: item.item_uid, message: errorText(err, "The case was not removed.") });
    }
  };

  if (error) return <ErrorAlert error={error} />;
  if (items === null) return <div className="empty-state">Loading cases...</div>;
  if (items.length === 0) {
    return (
      <div className="empty-state">
        No cases yet. Open a trace and use <strong>+ Add to Dataset</strong> on any span.
      </div>
    );
  }
  return (
    <div className="table-scroll">
      <table className="data-table">
        <thead>
          <tr>
            <th><ColHelp label="Case" tip="Dataset item used as a test case." /></th>
            <th><ColHelp label="Title" tip="Name given to the test case when it was added." /></th>
            <th><ColHelp label="Origin trace" tip="Open the trace this case came from. Cases added directly have no source trace." /></th>
            <th><ColHelp label="Added (UTC)" tip="Date and time the case was added to the dataset, in UTC." /></th>
            <th className="num-cell"><ColHelp label="Actions" tip="Remove this case from the dataset." /></th>
          </tr>
        </thead>
        <tbody>
          {items.map((item) => (
            <tr key={item.item_uid}>
              <td className="mono" title={item.item_uid}>
                {shortUid(item.item_uid)}
              </td>
              <td>{item.title || "-"}</td>
              <td>
                {item.source_session_uid ? (
                  <button
                    type="button"
                    className="dev-link"
                    title={item.source_session_uid}
                    onClick={() => onOpenSession(item.source_session_uid!)}
                  >
                    {shortUid(item.source_session_uid)}
                  </button>
                ) : (
                  <span className="muted">added directly</span>
                )}
              </td>
              <td className="mono muted">{formatUtc(item.created_at)}</td>
              <td className="cell-actions">
                {confirming === item.item_uid ? (
                  <span className="bar-group">
                    <button type="button" className="btn" onClick={() => setConfirming(null)}>
                      Keep
                    </button>
                    <button type="button" className="btn btn-danger" onClick={() => void remove(item)}>
                      Remove for good
                    </button>
                  </span>
                ) : (
                  <button
                    type="button"
                    className="btn"
                    aria-label={`Remove case ${item.item_uid}`}
                    onClick={() => setConfirming(item.item_uid)}
                  >
                    Remove
                  </button>
                )}
                {removeError?.id === item.item_uid ? (
                  <ErrorAlert error={removeError.message} className="mt-sm" />
                ) : null}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      <ErrorAlert error={moreError} />
      {hasMore ? (
        <div className="table-more">
          <span>
            {items.length.toLocaleString()} of {Math.max(dataset.item_count, items.length).toLocaleString()} cases
            loaded
          </span>
          <button type="button" className="dev-link" disabled={loadingMore} onClick={() => void loadMore()}>
            {loadingMore ? "Loading..." : "Load more"}
          </button>
        </div>
      ) : null}
    </div>
  );
}

function ResultBox({
  heading,
  run,
  result,
  candidate,
}: {
  readonly heading: string;
  readonly run: EvalRunSummary;
  readonly result: EvalCaseResult | null;
  readonly candidate: boolean;
}) {
  const cls = [
    "diff-box",
    candidate && result ? (result.passed ? "diff-box-pass" : "diff-box-fail") : "",
  ]
    .filter(Boolean)
    .join(" ");
  return (
    <div className={cls}>
      <div className="diff-head">
        <span className="sec-lbl">{heading}</span>
        <span className="diff-run" title={run.run_uid}>
          {runLabel(run)}
        </span>
      </div>
      {result ? (
        <>
          <div className="pill-row">
            <Pill tone={result.passed ? "ok" : "danger"}>{resultLabel(result)}</Pill>
            {isNumber(result.latency_ms) ? <Pill>{formatDurationMs(result.latency_ms)}</Pill> : null}
            {isNumber(result.cost_usd) ? <Pill>{formatUsd(result.cost_usd)}</Pill> : null}
          </div>
          {result.error_text ? <div className="alert alert-danger mt-sm">{result.error_text}</div> : null}
          <pre className="diff-output" tabIndex={0}>
            {prettyJson(result.output_json) || "(no output recorded)"}
          </pre>
        </>
      ) : (
        <div className="diff-missing">This run has no result for the case.</div>
      )}
    </div>
  );
}

function CaseDiff({ cmp, one }: { readonly cmp: EvalCompare; readonly one: EvalCompareCase }) {
  const badge = statusBadge(one);
  return (
    <div className="card">
      <div className="card-header">
        <h3 className="card-title">
          Case Diff · <span className="mono">{shortUid(one.item_uid)}</span>
          {one.title ? ` (${one.title})` : ""}
        </h3>
        <Pill tone={badge.tone}>
          {badge.label}: {resultLabel(one.baseline)} → {resultLabel(one.candidate)}
        </Pill>
      </div>
      <div className="diff-shared">
        <div>
          <div className="sec-lbl">Input (post-redaction)</div>
          <pre className="diff-output" tabIndex={0}>
            {prettyJson(one.input_json) || "(none)"}
          </pre>
        </div>
        <div>
          <div className="sec-lbl">Expected</div>
          <pre className="diff-output" tabIndex={0}>
            {prettyJson(one.expected_json) || "(none)"}
          </pre>
        </div>
      </div>
      <div className="diff-grid">
        <ResultBox heading="Baseline" run={cmp.baseline} result={one.baseline} candidate={false} />
        <ResultBox heading="Candidate" run={cmp.candidate} result={one.candidate} candidate />
      </div>
    </div>
  );
}

function RunPicker({
  label,
  runs,
  value,
  onChange,
}: {
  readonly label: string;
  readonly runs: ReadonlyArray<EvalRunSummary>;
  readonly value: string;
  readonly onChange: (runUid: string) => void;
}) {
  return (
    <label className="run-pick">
      <span>{label}</span>
      <select className="select" value={value} onChange={(e) => onChange(e.target.value)}>
        {runs.map((run) => (
          <option key={run.run_uid} value={run.run_uid}>
            {runLabel(run)} · {formatPct(run.pass_rate)}
          </option>
        ))}
      </select>
    </label>
  );
}

function SingleRun({ detail }: { readonly detail: EvalRunDetail }) {
  const { run, results } = detail;
  return (
    <div className="table-scroll">
      <table className="data-table">
        <thead>
          <tr>
            <th><ColHelp label="Case" tip="Dataset item used as a test case." /></th>
            <th><ColHelp label="Result" tip="Whether this case passed the evaluation." /></th>
            <th className="num-cell"><ColHelp label="Latency" tip="Time the evaluation took to produce a result for this case." /></th>
            <th className="num-cell"><ColHelp label="Cost" tip="Reported cost to run this case, in US dollars." /></th>
            <th><ColHelp label="Error" tip="Error message recorded while running the case, if any." /></th>
          </tr>
        </thead>
        <tbody>
          {results.map((result) => (
            <tr key={result.item_uid}>
              <td className="mono" title={result.item_uid}>
                {result.title || shortUid(result.item_uid)}
              </td>
              <td>
                <Pill tone={result.passed ? "ok" : "danger"}>{resultLabel(result)}</Pill>
              </td>
              <td className="num-cell">
                {isNumber(result.latency_ms) ? formatDurationMs(result.latency_ms) : "-"}
              </td>
              <td className="num-cell">{formatUsd(result.cost_usd)}</td>
              <td className="muted">{result.error_text ?? "-"}</td>
            </tr>
          ))}
          {results.length === 0 ? (
            <tr>
              <td colSpan={5} className="muted">
                Run {run.run_uid} recorded no case results.
              </td>
            </tr>
          ) : null}
        </tbody>
      </table>
    </div>
  );
}

export function EvalsView({
  onOpenSession,
  onChanged,
  showToast,
}: {
  readonly onOpenSession: (uid: string) => void;
  readonly onChanged: (count: number) => void;
  readonly showToast: ShowToast;
}) {
  const [datasets, setDatasets] = useState<ReadonlyArray<DatasetSummary> | null>(null);
  const [unsupported, setUnsupported] = useState(false);
  const [error, setError] = useState<AlertMessage | null>(null);
  const [offline, setOffline] = useState(false);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [runs, setRuns] = useState<ReadonlyArray<EvalRunSummary> | null>(null);
  const [runsError, setRunsError] = useState<AlertMessage | null>(null);
  const [baseline, setBaseline] = useState<string | null>(null);
  const [candidate, setCandidate] = useState<string | null>(null);
  const [cmp, setCmp] = useState<EvalCompare | null>(null);
  const [cmpError, setCmpError] = useState<AlertMessage | null>(null);
  const [single, setSingle] = useState<EvalRunDetail | null>(null);
  const [caseUid, setCaseUid] = useState<string | null>(null);
  const [showCases, setShowCases] = useState(false);
  const [creating, setCreating] = useState(false);

  const load = useCallback(async () => {
    try {
      const list = await fetchDatasets();
      setDatasets(list);
      onChanged(list.length);
      setSelectedId((cur) => (cur && list.some((d) => d.dataset_id === cur) ? cur : (list[0]?.dataset_id ?? null)));
      setError(null);
      setOffline(false);
      setUnsupported(false);
    } catch (err) {
      if (isUnsupported(err)) {
        setUnsupported(true);
        return;
      }
      setError(errorText(err, "Failed to load datasets."));
      setOffline(isUnreachable(err));
    }
  }, [onChanged]);

  useEffect(() => {
    void load();
  }, [load]);
  const reconnect = useCallback(() => void load(), [load]);
  useReconnect(offline, setOffline, reconnect);

  const selected = useMemo(
    () => datasets?.find((d) => d.dataset_id === selectedId) ?? null,
    [datasets, selectedId],
  );

  useEffect(() => {
    setRuns(null);
    setRunsError(null);
    setCmp(null);
    setSingle(null);
    setBaseline(null);
    setCandidate(null);
    if (!selectedId) return;
    const request = new AbortController();
    fetchEvalRuns({ dataset: selectedId, limit: 50 }, request.signal)
      .then((list) => {
        const pair = defaultRunPair(list);
        setRuns(list);
        setBaseline(pair.baseline);
        setCandidate(pair.candidate);
      })
      .catch((err) => {
        if (request.signal.aborted || isAbort(err)) return;
        setRuns([]);
        setRunsError(errorText(err, "Failed to load eval runs."));
      });
    return () => request.abort();
  }, [selectedId]);

  useEffect(() => {
    setCmp(null);
    setCmpError(null);
    if (!baseline || !candidate || baseline === candidate) return;
    const request = new AbortController();
    compareEvalRuns(baseline, candidate, request.signal)
      .then((result) => {
        setCmp(result);
        setCaseUid(sortCases(result.cases)[0]?.item_uid ?? null);
      })
      .catch((err) => {
        if (request.signal.aborted || isAbort(err)) return;
        setCmpError(errorText(err, "Failed to compare the two runs."));
      });
    return () => request.abort();
  }, [baseline, candidate]);

  const onlyRun = runs?.length === 1 ? (runs[0]?.run_uid ?? null) : null;
  useEffect(() => {
    setSingle(null);
    if (!onlyRun) return;
    const request = new AbortController();
    fetchEvalRun(onlyRun, request.signal)
      .then(setSingle)
      .catch((err) => {
        if (request.signal.aborted || isAbort(err)) return;
        setRunsError(errorText(err, "Failed to load the eval run."));
      });
    return () => request.abort();
  }, [onlyRun]);

  const cases = useMemo(() => (cmp ? sortCases(cmp.cases) : []), [cmp]);
  const openCase = cases.find((c) => c.item_uid === caseUid) ?? cases[0] ?? null;
  const summary = useMemo(() => (cmp ? summarizeCompare(cmp) : null), [cmp]);
  const command = evalCliCommand(selected?.name ?? null, candidate ?? baseline);

  return (
    <div className="page-wrap">
      <PageHead
        title="Datasets & Evals: Turn Any Real Trace Into a Regression Gate"
        aside={
          unsupported ? null : (
            <CommandBar command={command} label="Command that runs this dataset as an eval" />
          )
        }
        stacked
      >
        Promote failing coding-agent or production traces into versioned datasets, run local or CI
        evaluations with <code>tapekeep eval run</code>, and diff pass rate, latency and cost
        across prompts or models.
      </PageHead>

      {unsupported ? (
        <UnsupportedNotice feature="Datasets & Evals" endpoint="/v1/datasets" />
      ) : (
        <>
          <ErrorAlert error={error} />

          <div className="section-bar">
            <span className="sec-lbl">
              Datasets{datasets ? ` (${datasets.length.toLocaleString()})` : ""}
            </span>
            <button type="button" className="btn btn-primary" onClick={() => setCreating(true)}>
              + New Dataset
            </button>
          </div>

          {datasets === null ? (
            error ? null : (
              <div className="empty-state">Loading datasets...</div>
            )
          ) : datasets.length === 0 ? (
            <div className="card empty-card">
              <strong>No datasets yet.</strong>
              <span className="muted">
                Create one here, then open any trace and use <strong>+ Add to Dataset</strong> on a
                span to turn it into a regression case.
              </span>
            </div>
          ) : (
            <div className="card-grid">
              {datasets.map((d) => (
                <button
                  key={d.dataset_id}
                  type="button"
                  className="card dataset-card"
                  aria-pressed={d.dataset_id === selectedId}
                  onClick={() => setSelectedId(d.dataset_id)}
                >
                  <span className="card-header">
                    <strong className="card-title" title={d.name}>
                      {d.name}
                    </strong>
                    <Pill tone={d.dataset_id === selectedId ? "cobalt" : "plain"}>
                      {d.item_count.toLocaleString()} case{d.item_count === 1 ? "" : "s"}
                    </Pill>
                  </span>
                  <span className="card-sub">{d.description || "No description."}</span>
                  <span className="dataset-foot">
                    {isNumber(d.latest_pass_rate) ? (
                      <Pill tone={passTone(d.latest_pass_rate)} title="Share of cases that passed in the latest run.">
                        {formatPct(d.latest_pass_rate)} latest pass rate
                      </Pill>
                    ) : (
                      <Pill>not run yet</Pill>
                    )}
                    <span className="muted mono">
                      {d.run_count.toLocaleString()} run{d.run_count === 1 ? "" : "s"}
                    </span>
                  </span>
                </button>
              ))}
            </div>
          )}

          {selected ? (
            <>
              <div className="card">
                <div className="card-header">
                  <div>
                    <h3 className="card-title">Cases · {selected.name}</h3>
                    <div className="card-sub">
                      {selected.item_count.toLocaleString()} case{selected.item_count === 1 ? "" : "s"} promoted
                      from redacted traces
                    </div>
                  </div>
                  <button
                    type="button"
                    className={showCases ? "btn btn-active" : "btn"}
                    aria-expanded={showCases}
                    onClick={() => setShowCases((v) => !v)}
                  >
                    {showCases ? "Hide cases" : "Show cases"}
                  </button>
                </div>
                {showCases ? (
                  <CasesPanel
                    key={selected.dataset_id}
                    dataset={selected}
                    onOpenSession={onOpenSession}
                    onChanged={() => void load()}
                    showToast={showToast}
                  />
                ) : null}
              </div>

              <div className="card">
                <div className="card-header card-header-wrap">
                  <div>
                    <h3 className="card-title">Run Comparison · {selected.name}</h3>
                    {runs && runs.length >= 2 && baseline && candidate ? (
                      <div className="run-pickers">
                        <RunPicker label="Baseline" runs={runs} value={baseline} onChange={setBaseline} />
                        <span className="muted">vs</span>
                        <RunPicker label="Candidate" runs={runs} value={candidate} onChange={setCandidate} />
                      </div>
                    ) : (
                      <div className="card-sub">Compare any two runs of this dataset</div>
                    )}
                  </div>
                  {summary ? (
                    <div className="pill-row">
                      <Pill tone={DELTA_PILL[summary.passRate.tone]}>
                        <ColHelp label={summary.passRate.text} tip="Share of cases that passed in each run. The change is in percentage points." />
                      </Pill>
                      <Pill tone={DELTA_PILL[summary.cost.tone]}>
                        <ColHelp label={summary.cost.text} tip="Total cost in US dollars for each run and the percentage change from baseline." />
                      </Pill>
                      <Pill tone={DELTA_PILL[summary.p95.tone]}>
                        <ColHelp label={summary.p95.text} tip="95% of cases finished within this time. Lower times mean faster runs." />
                      </Pill>
                    </div>
                  ) : null}
                </div>

                <ErrorAlert error={runsError} />
                <ErrorAlert error={cmpError} />

                {runs === null ? (
                  <div className="empty-state">Loading eval runs...</div>
                ) : runs.length === 0 ? (
                  runsError ? null : (
                    <div className="empty-state">
                      No eval runs for this dataset yet. Run the command above; the result appears
                      here.
                    </div>
                  )
                ) : runs.length === 1 ? (
                  <>
                    <div className="notice notice-inline" role="note">
                      One run so far ({runLabel(runs[0]!)} · {formatPct(runs[0]!.pass_rate)} pass).
                      Run again with <code>--baseline {runs[0]!.run_uid}</code> to get a comparison.
                    </div>
                    {single ? <SingleRun detail={single} /> : null}
                  </>
                ) : baseline === candidate ? (
                  <div className="empty-state">Pick two different runs to compare.</div>
                ) : !cmp ? (
                  cmpError ? null : (
                    <div className="empty-state">Comparing runs...</div>
                  )
                ) : (
                  <div className="table-scroll">
                    <table className="data-table">
                      <thead>
                        <tr>
                          <th><ColHelp label="Case" tip="Dataset item used as a test case." /></th>
                          <th><ColHelp label="Origin trace" tip="Open the trace this case came from. Cases added directly have no source trace." /></th>
                          <th><ColHelp label="Baseline" tip="Result from the reference run." /></th>
                          <th><ColHelp label="Candidate" tip="Result from the run being compared with the baseline." /></th>
                          <th className="num-cell"><ColHelp label="Latency Δ" tip="Candidate time minus baseline time. Negative values mean the candidate was faster." /></th>
                          <th className="num-cell"><ColHelp label="Cost Δ" tip="Candidate cost minus baseline cost in US dollars. Negative values mean the candidate cost less." /></th>
                          <th><ColHelp label="Status" tip="How the outcome changed between runs, including cases added or removed." /></th>
                        </tr>
                      </thead>
                      <tbody>
                        {cases.map((one) => {
                          const badge = statusBadge(one);
                          const ms = delta(one.baseline?.latency_ms, one.candidate?.latency_ms);
                          const usd = delta(one.baseline?.cost_usd, one.candidate?.cost_usd);
                          return (
                            <tr
                              key={one.item_uid}
                              className="row-click"
                              data-selected={one.item_uid === openCase?.item_uid ? "true" : "false"}
                              tabIndex={0}
                              onClick={() => setCaseUid(one.item_uid)}
                              onKeyDown={(ev) => {
                                if (ev.key === "Enter" || ev.key === " ") {
                                  ev.preventDefault();
                                  setCaseUid(one.item_uid);
                                }
                              }}
                            >
                              <td title={one.item_uid}>
                                <span className="mono">{shortUid(one.item_uid)}</span>
                                {one.title ? <span className="case-title"> {one.title}</span> : null}
                              </td>
                              <td>
                                {one.source_session_uid ? (
                                  <button
                                    type="button"
                                    className="dev-link"
                                    title={one.source_session_uid}
                                    onClick={(ev) => {
                                      ev.stopPropagation();
                                      onOpenSession(one.source_session_uid!);
                                    }}
                                  >
                                    {shortUid(one.source_session_uid)}
                                  </button>
                                ) : (
                                  <span className="muted">-</span>
                                )}
                              </td>
                              <td className="mono">{resultLabel(one.baseline)}</td>
                              <td className="mono">{resultLabel(one.candidate)}</td>
                              <td className={`num-cell delta-${deltaTone(ms, true)}`}>{formatMsDelta(ms)}</td>
                              <td className={`num-cell delta-${deltaTone(usd, true)}`}>
                                {formatUsdDelta(usd)}
                              </td>
                              <td>
                                <Pill tone={badge.tone}>{badge.label}</Pill>
                              </td>
                            </tr>
                          );
                        })}
                        {cases.length === 0 ? (
                          <tr>
                            <td colSpan={7} className="muted">
                              These two runs share no cases.
                            </td>
                          </tr>
                        ) : null}
                      </tbody>
                    </table>
                  </div>
                )}
              </div>

              {cmp && openCase ? <CaseDiff cmp={cmp} one={openCase} /> : null}
            </>
          ) : null}
        </>
      )}

      {creating ? (
        <NewDatasetDrawer
          taken={(datasets ?? []).map((d) => d.name)}
          onClose={() => setCreating(false)}
          onCreated={(dataset) => {
            setCreating(false);
            setSelectedId(dataset.dataset_id);
            showToast(`Created dataset ${dataset.name}`);
            void load();
          }}
        />
      ) : null}
    </div>
  );
}
