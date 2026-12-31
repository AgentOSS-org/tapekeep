import { type FormEvent, useEffect, useState } from "react";
import {
  type DatasetSummary,
  type ScoreRecord,
  addDatasetItem,
  createDataset,
  createScore,
  deleteScore,
  fetchDatasets,
  isUnsupported,
} from "./api";
import { formatScore, formatUtc, scoreTone } from "./format";
import { type ActionError, type AlertMessage, ErrorAlert, Field, Modal, Pill, type ShowToast, errorText } from "./shared";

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
  const [label, setLabel] = useState("");
  const [comment, setComment] = useState("");
  const [removeError, setRemoveError] = useState<ActionError | null>(null);
  const [confirming, setConfirming] = useState<string | null>(null);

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
    const parsed = value.trim() === "" ? null : Number(value);
    if (parsed !== null && !Number.isFinite(parsed)) {
      setError("The value must be a number, like 0.5.");
      return;
    }
    if (parsed === null && !label.trim()) {
      setError("Give the score a value or a label.");
      return;
    }
    const saved = await send({
      name: name.trim() || QUICK_SCORE_NAME,
      value_num: parsed,
      label: label.trim() || null,
      comment: comment.trim() || null,
    });
    if (saved) {
      setCustom(false);
      setComment("");
      setLabel("");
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
      <div className="sec-lbl">{eventUid ? "Score this span" : "Score this trace"}</div>
      <div className="score-row">
        <button
          type="button"
          className="btn btn-good"
          disabled={busy}
          onClick={() => void send({ name: QUICK_SCORE_NAME, value_num: 1, label: "correct", comment: null })}
        >
          Correct (1.0)
        </button>
        <button
          type="button"
          className="btn btn-danger"
          disabled={busy}
          onClick={() => void send({ name: QUICK_SCORE_NAME, value_num: 0, label: "regression", comment: null })}
        >
          Regression (0.0)
        </button>
        <button
          type="button"
          className={custom ? "btn btn-active" : "btn"}
          aria-expanded={custom}
          onClick={() => setCustom((v) => !v)}
        >
          Custom score
        </button>
      </div>

      {custom ? (
        <form className="score-form" onSubmit={(ev) => void sendCustom(ev)}>
          <Field label="Name">
            <input className="input" value={name} onChange={(e) => setName(e.target.value)} required />
          </Field>
          <Field label="Value">
            <input
              className="input"
              inputMode="decimal"
              value={value}
              onChange={(e) => setValue(e.target.value)}
              placeholder="0.0 to 1.0"
            />
          </Field>
          <Field label="Label">
            <input
              className="input"
              value={label}
              onChange={(e) => setLabel(e.target.value)}
              placeholder="optional, e.g. pass"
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
          <button type="submit" className="btn btn-primary" disabled={busy}>
            Save score
          </button>
        </form>
      ) : null}

      <ErrorAlert error={error} className="mt-sm" />

      <ErrorAlert error={loadError} className="mt-sm" />
      {scores.length === 0 ? (
        loadError ? null : <div className="score-none">No scores on this {eventUid ? "span" : "trace"} yet.</div>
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

const NEW_DATASET = "__new__";

export function AddToDatasetModal({
  sessionUid,
  eventUid,
  defaultTitle,
  what,
  onClose,
  onAdded,
  showToast,
}: {
  readonly sessionUid: string;
  readonly eventUid: string | null;
  readonly defaultTitle: string;
  readonly what: string;
  readonly onClose: () => void;
  readonly onAdded: () => void;
  readonly showToast: ShowToast;
}) {
  const [datasets, setDatasets] = useState<ReadonlyArray<DatasetSummary> | null>(null);
  const [unsupported, setUnsupported] = useState(false);
  const [chosen, setChosen] = useState("");
  const [newName, setNewName] = useState("");
  const [newDescription, setNewDescription] = useState("");
  const [title, setTitle] = useState(defaultTitle);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<AlertMessage | null>(null);

  useEffect(() => {
    const request = new AbortController();
    fetchDatasets(request.signal)
      .then((list) => {
        setDatasets(list);
        setChosen(list[0]?.dataset_id ?? NEW_DATASET);
      })
      .catch((err) => {
        if (request.signal.aborted) return;
        if (isUnsupported(err)) setUnsupported(true);
        else setError(errorText(err, "Failed to load datasets."));
        setDatasets([]);
        setChosen(NEW_DATASET);
      });
    return () => request.abort();
  }, []);

  const submit = async (ev: FormEvent) => {
    ev.preventDefault();
    setBusy(true);
    setError(null);
    try {
      let target = datasets?.find((d) => d.dataset_id === chosen) ?? null;
      if (!target) {
        target = await createDataset(newName.trim(), newDescription.trim());
        setDatasets((known) => [...(known ?? []), target!]);
        setChosen(target.dataset_id);
      }
      const item = await addDatasetItem(target.dataset_id, {
        source_session_uid: sessionUid,
        ...(eventUid ? { source_event_uid: eventUid } : {}),
        ...(title.trim() ? { title: title.trim() } : {}),
      });
      showToast(`Added ${what} to dataset ${target.name} as ${item.item_uid}`);
      onAdded();
      onClose();
    } catch (err) {
      setError(errorText(err, "The case was not added."));
    } finally {
      setBusy(false);
    }
  };

  const creating = chosen === NEW_DATASET;
  return (
    <Modal
      title="Add to dataset"
      sub={`Promote this redacted ${what} into an eval case`}
      onClose={onClose}
      footer={
        unsupported ? null : (
          <>
            <ErrorAlert error={error} />
            <button type="button" className="btn" onClick={onClose}>
              Cancel
            </button>
            <button
              type="submit"
              form="add-to-dataset"
              className="btn btn-primary"
              disabled={busy || datasets === null || (creating && !newName.trim())}
            >
              {busy ? "Adding..." : creating ? "Create dataset & add case" : "Add case"}
            </button>
          </>
        )
      }
    >
      {unsupported ? (
        <div className="notice notice-inline" role="status">
          Datasets need the v2 observability API. This tapekeepd does not support{" "}
          <code>/v1/datasets</code>.
        </div>
      ) : (
        <form id="add-to-dataset" className="form-stack" onSubmit={(ev) => void submit(ev)}>
          <div>
            <div className="form-label">Dataset</div>
            {datasets === null ? (
              <div className="muted">Loading datasets...</div>
            ) : (
              <div className="choice-list" role="radiogroup" aria-label="Dataset">
                {datasets.map((d) => (
                  <label key={d.dataset_id} className="choice" data-on={chosen === d.dataset_id}>
                    <input
                      type="radio"
                      name="dataset"
                      checked={chosen === d.dataset_id}
                      onChange={() => setChosen(d.dataset_id)}
                    />
                    <span className="choice-name">{d.name}</span>
                    <span className="choice-meta">
                      {d.item_count.toLocaleString()} case{d.item_count === 1 ? "" : "s"}
                    </span>
                  </label>
                ))}
                <label className="choice" data-on={creating}>
                  <input
                    type="radio"
                    name="dataset"
                    checked={creating}
                    onChange={() => setChosen(NEW_DATASET)}
                  />
                  <span className="choice-name">+ New dataset</span>
                </label>
              </div>
            )}
          </div>
          {creating ? (
            <>
              <Field label="New dataset name">
                <input
                  className="input"
                  value={newName}
                  onChange={(e) => setNewName(e.target.value)}
                  placeholder="auth-bugfixes-v2"
                  required
                />
              </Field>
              <Field label="Description">
                <input
                  className="input"
                  value={newDescription}
                  onChange={(e) => setNewDescription(e.target.value)}
                  placeholder="optional"
                />
              </Field>
            </>
          ) : null}
          <Field
            label="Case title"
            hint="The case's input and expected output are filled from the redacted trace on the server."
          >
            <input className="input" value={title} onChange={(e) => setTitle(e.target.value)} />
          </Field>
          <div className="form-source">
            <span>source_session_uid</span>
            <code>{sessionUid}</code>
            {eventUid ? (
              <>
                <span>source_event_uid</span>
                <code>{eventUid}</code>
              </>
            ) : null}
          </div>
        </form>
      )}
    </Modal>
  );
}
