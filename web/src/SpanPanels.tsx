import { type FormEvent, useEffect, useMemo, useState } from "react";
import {
  type DatasetSummary,
  type ScoreRecord,
  type StoredEvent,
  addDatasetItem,
  createDataset,
  createScore,
  deleteScore,
  fetchDatasets,
  isUnsupported,
} from "./api";
import { formatScore, formatUtc, scoreTone } from "./format";
import {
  type ActionError,
  type AlertMessage,
  CommandBar,
  ErrorAlert,
  Field,
  Modal,
  Pill,
  type ShowToast,
  errorText,
} from "./shared";

import { datasetNameProblem, datasetSnapshot, evalCliCommand } from "./evals";

const QUICK_SCORE_NAME = "correctness";

export function ScorePanel({
  sessionUid,
  eventUid,
  scores,
  loadError,
  unsupported,
  onCreated,
  onDeleted,
}: {
  readonly sessionUid: string;
  readonly eventUid: string | null;
  readonly scores: ReadonlyArray<ScoreRecord>;
  readonly unsupported: boolean;
  readonly loadError: AlertMessage | null;
  readonly onCreated: (score: ScoreRecord) => void;
  readonly onDeleted: (scoreUid: string) => void;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<AlertMessage | null>(null);
  const [custom, setCustom] = useState(false);
  const [name, setName] = useState(QUICK_SCORE_NAME);
  const [value, setValue] = useState("0.5");
  const [labelOnly, setLabelOnly] = useState(false);
  const [label, setLabel] = useState("");
  const [comment, setComment] = useState("");
  const [removeError, setRemoveError] = useState<ActionError | null>(null);
  const [confirming, setConfirming] = useState<string | null>(null);

  const invalidValue = !labelOnly && (!value.trim() || !(Number(value) >= 0 && Number(value) <= 1));
  const invalidLabel = labelOnly && !label.trim();

  const send = async (score: {
    readonly name: string;
    readonly value_num: number | null;
    readonly label: string | null;
    readonly comment: string | null;
  }) => {
    setBusy(true);
    setError(null);
    try {
      onCreated(
        await createScore({ session_uid: sessionUid, event_uid: eventUid, source: "human", ...score }),
      );
      return true;
    } catch (err) {
      setError(errorText(err, "The score was not saved."));
      return false;
    } finally {
      setBusy(false);
    }
  };

  const sendCustom = async (ev: FormEvent) => {
    ev.preventDefault();
    if (invalidValue || invalidLabel || !name.trim()) return;
    const saved = await send({
      name: name.trim() || QUICK_SCORE_NAME,
      value_num: labelOnly ? null : Number(value),
      label: label.trim() || null,
      comment: comment.trim() || null,
    });
    if (saved) {
      setCustom(false);
      setComment("");
      setLabel("");
      setLabelOnly(false);
    }
  };

  const remove = async (scoreUid: string) => {
    setConfirming(null);
    setRemoveError(null);
    try {
      await deleteScore(scoreUid);
      onDeleted(scoreUid);
    } catch (err) {
      setRemoveError({ id: scoreUid, message: errorText(err, "The score was not deleted.") });
    }
  };

  if (unsupported) {
    return (
      <div>
        <div className="sec-lbl">Scores</div>
        <div className="notice notice-inline" role="status">
          Scoring needs the v2 observability API. This tapekeepd does not support{" "}
          <code>/v1/sessions/&#123;uid&#125;/scores</code>.
        </div>
      </div>
    );
  }

  return (
    <div>
      <strong>Was this {eventUid ? "span" : "trace"} right?</strong>
      <div className="guide-three verdicts">
        {(
          [
            ["Correct", 1, "good"],
            ["Partial", 0.5, "partial"],
            ["Regression", 0, "danger"],
          ] as const
        ).map(([verdict, n, tone]) => (
          <button
            key={verdict}
            type="button"
            className={`btn btn-${tone}`}
            disabled={busy}
            onClick={() =>
              void send({ name: QUICK_SCORE_NAME, value_num: n, label: verdict.toLowerCase(), comment: null })
            }
          >
            {verdict} <span>{n.toFixed(1)}</span>
          </button>
        ))}
      </div>
      <div className="form-hint">
        Saves right away as <code>correctness</code>. You can undo it.
      </div>
      <button
        type="button"
        className="dev-link custom-score"
        aria-expanded={custom}
        onClick={() => setCustom((v) => !v)}
      >
        {custom ? "▾" : "▸"} Score something else or add a comment
      </button>
      {custom ? (
        <form className="form-stack" onSubmit={(ev) => void sendCustom(ev)}>
          <div className="bar-group">
            {["correctness", "groundedness", "safety", "efficiency"].map((metric) => (
              <button
                key={metric}
                type="button"
                className="btn mono"
                aria-pressed={name === metric}
                onClick={() => setName(metric)}
              >
                {metric}
              </button>
            ))}
          </div>
          <Field label="Metric">
            <input
              className="input"
              value={name}
              maxLength={120}
              onChange={(e) => setName(e.target.value)}
              required
            />
          </Field>
          <label className="check-row">
            <input type="checkbox" checked={labelOnly} onChange={(e) => setLabelOnly(e.target.checked)} />
            Label only, no number
          </label>
          {!labelOnly && (
            <>
              <label className="bar-group">
                0.0
                <input
                  aria-label="Score from 0 to 1"
                  className="score-scale"
                  type="range"
                  min={0}
                  max={1}
                  step={0.05}
                  value={Number.isFinite(Number(value)) ? value : 0}
                  onChange={(e) => setValue(e.target.value)}
                />
                1.0
              </label>
              <Field
                label="Value"
                hint={
                  invalidValue
                    ? "Use a number from 0 to 1."
                    : "0 is wrong, 1 is right. Under 0.70 shows as a low score."
                }
              >
                <input
                  className="input"
                  inputMode="decimal"
                  aria-invalid={invalidValue}
                  value={value}
                  onChange={(e) => setValue(e.target.value)}
                  placeholder="0.0 to 1.0"
                />
              </Field>
            </>
          )}
          <Field label="Label" hint={invalidLabel ? "Enter a label or give it a number." : null}>
            <input
              className="input"
              value={label}
              aria-invalid={invalidLabel}
              required={labelOnly}
              maxLength={200}
              onChange={(e) => setLabel(e.target.value)}
              placeholder="e.g. pass"
            />
          </Field>
          <Field label="Comment">
            <input
              className="input"
              value={comment}
              onChange={(e) => setComment(e.target.value)}
              placeholder="optional"
            />
          </Field>
          <button
            type="submit"
            className="btn btn-primary"
            disabled={busy || !name.trim() || invalidValue || invalidLabel}
          >
            Save score
          </button>
        </form>
      ) : null}

      <ErrorAlert error={error} className="mt-sm" />

      <ErrorAlert error={loadError} className="mt-sm" />
      {scores.length === 0 ? (
        loadError ? null : (
          <div className="score-none">No scores on this {eventUid ? "span" : "trace"} yet.</div>
        )
      ) : (
        <ul className="score-list">
          {scores.map((score) => (
            <li key={score.score_uid} className="score-item">
              <span className="score-name">{score.name}</span>
              <Pill tone={scoreTone(score.value_num)}>{formatScore(score.value_num)}</Pill>
              {score.label ? <Pill>{score.label}</Pill> : null}
              <span className="score-meta" title={score.created_at}>
                {score.source} · @{score.actor_handle} · {formatUtc(score.created_at)}
              </span>
              {score.comment ? <span className="score-comment">{score.comment}</span> : null}
              {confirming === score.score_uid ? (
                <span className="score-actions">
                  <button type="button" className="dev-link" onClick={() => setConfirming(null)}>
                    Keep
                  </button>
                  <button
                    type="button"
                    className="dev-link dev-link-danger"
                    onClick={() => void remove(score.score_uid)}
                  >
                    Delete for good
                  </button>
                </span>
              ) : (
                <button
                  type="button"
                  className="dev-link score-actions"
                  aria-label={`Delete score ${score.name} ${formatScore(score.value_num)}`}
                  onClick={() => setConfirming(score.score_uid)}
                >
                  Delete
                </button>
              )}
              {removeError?.id === score.score_uid ? <ErrorAlert error={removeError.message} /> : null}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

export function AddToDatasetModal({
  events,
  sessionUid,
  eventUid,
  defaultTitle,
  what,
  onClose,
  onAdded,
  showToast,
}: {
  events: readonly StoredEvent[];
  sessionUid: string;
  eventUid: string | null;
  defaultTitle: string;
  what: string;
  onClose: () => void;
  onAdded: () => void;
  showToast: ShowToast;
}) {
  const [datasets, setDatasets] = useState<readonly DatasetSummary[] | null>(null);
  const [unsupported, setUnsupported] = useState(false);
  const [query, setQuery] = useState("");
  const [description, setDescription] = useState("");
  const [title, setTitle] = useState(defaultTitle.slice(0, 300));
  const [targetUid, setTargetUid] = useState(eventUid);
  function selectScope(uid: string | null) {
    setTargetUid(uid);
    if (title === defaultTitle.slice(0, 300) || !title) setTitle(uid ? defaultTitle.slice(0, 300) : "");
  }
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<AlertMessage | null>(null);
  const [done, setDone] = useState("");
  const [check, setCheck] = useState(false);
  const [needle, setNeedle] = useState("");
  const { input, expected } = useMemo(() => datasetSnapshot(events, targetUid), [events, targetUid]);
  const selected = datasets?.find((d) => d.name === query.trim());
  const filtered = datasets?.filter((d) => d.name.toLowerCase().includes(query.trim().toLowerCase()));
  const problem = selected ? null : datasetNameProblem(query);
  const blocked = busy || !datasets || !!problem || !input || (check && !needle.trim());

  useEffect(() => {
    const request = new AbortController();
    fetchDatasets(request.signal)
      .then(setDatasets)
      .catch((err) => {
        if (request.signal.aborted) return;
        if (isUnsupported(err)) setUnsupported(true);
        else setError(errorText(err, "Failed to load datasets."));
      });
    return () => request.abort();
  }, []);

  async function submit(ev: FormEvent) {
    ev.preventDefault();
    if (blocked) return;
    setBusy(true);
    setError(null);
    try {
      const target = selected ?? (await createDataset(query.trim(), description.trim()));
      if (!selected) {
        setDatasets((ds) => [target, ...(ds ?? [])]);
        setQuery(target.name);
        onAdded();
      }
      await addDatasetItem(target.dataset_id, {
        source_session_uid: sessionUid,
        ...(targetUid ? { source_event_uid: targetUid } : {}),
        ...(title.trim() ? { title: title.trim() } : {}),
        input_json: input,
        expected_json: check ? { ...expected, contains: needle } : expected,
      });
      setDone(target.name);
      showToast(`Added ${targetUid ? what : "trace"} to ${target.name}`);
      onAdded();
    } catch (err) {
      setError(errorText(err, "The case was not added."));
    } finally {
      setBusy(false);
    }
  }
  return (
    <Modal
      title="Add to dataset"
      sub="Turn a redacted trace into a case you can replay"
      onClose={onClose}
      footer={
        unsupported || done ? null : (
          <>
            <ErrorAlert error={error} />
            <button type="button" className="btn" onClick={onClose}>
              Cancel
            </button>
            <button type="submit" className="btn btn-primary" form="add-to-dataset" disabled={blocked}>
              {busy ? "Adding…" : selected || !query ? "Add case" : "Create dataset & add case"}
            </button>
          </>
        )
      }
    >
      {unsupported ? (
        <div className="notice">This server does not support datasets yet.</div>
      ) : done ? (
        <div className="form-stack">
          <strong>Added to {done}</strong>
          <span>
            Replace the example script with your evaluator. It receives each case as JSON on standard input.
          </span>
          <CommandBar label="Run this dataset" command={evalCliCommand(done, null)} />
          <button type="button" className="btn btn-primary" onClick={onClose}>
            Done
          </button>
        </div>
      ) : (
        <form id="add-to-dataset" className="form-stack" onSubmit={(e) => void submit(e)}>
          <div className="guide-line">
            <strong>What the case holds</strong>
            {eventUid && (
              <div className="seg-group">
                <button
                  type="button"
                  className="seg-btn"
                  aria-pressed={!!targetUid}
                  onClick={() => selectScope(eventUid)}
                >
                  Span #{events.find((e) => e.event_uid === eventUid)?.seq_num}
                </button>
                <button
                  type="button"
                  className="seg-btn"
                  aria-pressed={!targetUid}
                  onClick={() => selectScope(null)}
                >
                  Whole trace
                </button>
              </div>
            )}
          </div>
          <div className="case-preview">
            <div>
              Input<pre>{input?.text ?? "No preceding user message. Choose a different span or trace."}</pre>
            </div>
            <div>
              Expected answer<pre>{expected?.text ?? "No answer recorded"}</pre>
            </div>
          </div>
          <span className="form-hint">
            {targetUid
              ? "This span and its nearest question or answer."
              : "First user message and last assistant answer."}{" "}
            Secrets stay masked.
          </span>
          <Field
            label="Dataset"
            hint={query && problem ? problem : "Choose a match or type a new name to create a dataset."}
          >
            <input
              className="input"
              value={query}
              disabled={!datasets || busy}
              onChange={(e) => setQuery(e.target.value)}
              placeholder="Search, or type a new name"
              autoComplete="off"
              aria-invalid={!!query && !!problem}
            />
          </Field>
          {filtered?.length ? (
            <div className="choice-list">
              {filtered.map((d) => (
                <label className="choice" key={d.dataset_id} data-on={d === selected}>
                  <input
                    type="radio"
                    name="dataset"
                    checked={d === selected}
                    onChange={() => setQuery(d.name)}
                  />
                  <span className="choice-name">{d.name}</span>
                  <span className="choice-meta">{d.item_count} cases</span>
                </label>
              ))}
            </div>
          ) : null}
          {!selected && !problem && (
            <Field label={`New dataset “${query.trim()}” · description (optional)`}>
              <input
                className="input"
                maxLength={2000}
                value={description}
                onChange={(e) => setDescription(e.target.value)}
              />
            </Field>
          )}
          <strong>How a run is judged</strong>
          <label className="check-row">
            <input type="radio" name="check" checked={!check} onChange={() => setCheck(false)} />
            My command decides
          </label>
          <label className="check-row">
            <input type="radio" name="check" checked={check} onChange={() => setCheck(true)} />
            The answer must contain text
          </label>
          {check && (
            <input
              className="input"
              aria-label="Required text"
              value={needle}
              onChange={(e) => setNeedle(e.target.value)}
              placeholder="Text to look for"
            />
          )}
          <span className="form-hint">
            Exit code 0 passes{check ? " if the output contains that text" : ""}. A verdict from your command
            overrides the text check. The expected answer is kept for reference.
          </span>
          <Field label="Case title (optional)">
            <input
              className="input"
              value={title}
              maxLength={300}
              onChange={(e) => setTitle(e.target.value)}
            />
          </Field>
          <div className="form-source">
            <span>Trace</span>
            <code>{sessionUid}</code>
            {targetUid && (
              <>
                <span>Span</span>
                <code>{targetUid}</code>
              </>
            )}
          </div>
        </form>
      )}
    </Modal>
  );
}
