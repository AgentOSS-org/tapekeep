import { useEffect, useState } from "react";
import {
  type SignalProposal,
  approveProposal,
  dismissProposal,
  isUnsupported,
  pendingProposals,
} from "./api";
import { type AlertMessage, type LiveFeed, ErrorAlert, Pill, errorText } from "./shared";
import { parseRuleJson, severityTone } from "./signals";
import { prettyJson } from "./format";
import { summary } from "./ruleData";

interface Props {
  canManage: boolean;
  onOpenSession: (uid: string) => void;
  onEdit: (proposal: SignalProposal) => void;
  onReviewed: (message: string) => void;
}

function ProposalCard({ p, canManage, onOpenSession, onEdit, onReviewed }: Props & { p: SignalProposal }) {
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState("");
  const [dismissing, setDismissing] = useState(false);
  const [error, setError] = useState<AlertMessage | null>(null);
  const parsed = parseRuleJson(prettyJson(p.rule_json));
  const judge = p.mode === "llm";
  async function review(dismiss: boolean) {
    setBusy(true);
    setError(null);
    try {
      if (dismiss) await dismissProposal(p.proposal_id, note);
      else await approveProposal(p.proposal_id, { enabled: !judge });
      onReviewed(`${dismiss ? "Dismissed" : "Approved"} ${p.name}`);
    } catch (err) {
      setError(errorText(err, "The proposal was not reviewed."));
    } finally {
      setBusy(false);
    }
  }
  return (
    <article className={`signal-card signal-${severityTone(p.severity)}`} aria-label={`Proposal ${p.name}`}>
      <div className="guide-line">
        <div className="bar-group">
          <strong className="mono">{p.name}</strong>
          <Pill tone={severityTone(p.severity)}>{p.severity}</Pill>
          <span className="muted">
            @{p.proposed_by_actor} via {p.proposed_by_source.toUpperCase()}
          </span>
        </div>
        {judge ? (
          <Pill>Stored only</Pill>
        ) : (
          <Pill tone="cobalt">
            Matched {p.preview_matched_count} of {p.preview_scanned_count} recent traces
          </Pill>
        )}
      </div>
      <div>
        {!judge && "Flag a trace when "}
        {parsed.ok ? summary(parsed.value) : p.description}.
      </div>
      <div className="proposal-why">
        <strong>Agent rationale</strong> {p.rationale}
      </div>
      <div className="guide-line">
        <div className="bar-group">
          {p.sample_session_uids.map((uid) => (
            <button className="dev-link" key={uid} onClick={() => onOpenSession(uid)}>
              Trace {uid} →
            </button>
          ))}
        </div>
        {canManage &&
          (!dismissing ? (
            <div className="bar-group">
              <button className="btn" disabled={busy} onClick={() => setDismissing(true)}>
                Dismiss
              </button>
              <button className="btn" disabled={busy} onClick={() => onEdit(p)}>
                Edit in Builder
              </button>
              <button className="btn btn-primary" disabled={busy} onClick={() => void review(false)}>
                {judge ? "Approve disabled" : "Approve & Enable"}
              </button>
            </div>
          ) : (
            <form
              className="bar-group"
              onSubmit={(e) => {
                e.preventDefault();
                void review(true);
              }}
            >
              <input
                className="input"
                aria-label="Review note"
                value={note}
                placeholder="Review note (optional)"
                maxLength={500}
                onChange={(e) => setNote(e.target.value)}
              />
              <button type="button" className="btn" onClick={() => setDismissing(false)}>
                Cancel
              </button>
              <button className="btn btn-danger" disabled={busy}>
                Dismiss proposal
              </button>
            </form>
          ))}
      </div>
      <ErrorAlert error={error} />
    </article>
  );
}

export function Proposals({ live, revision, ...props }: Props & { live: LiveFeed; revision: number }) {
  const [list, setList] = useState<SignalProposal[]>([]);
  const [error, setError] = useState<AlertMessage | null>(null);
  const [unsupported, setUnsupported] = useState(false);
  useEffect(() => {
    if (unsupported) return;
    let pending: AbortController | undefined;
    async function refresh() {
      if (pending || document.hidden) return;
      pending = new AbortController();
      try {
        const result = await pendingProposals(pending.signal);
        if (!pending.signal.aborted) {
          setList(result);
          setError(null);
        }
      } catch (err) {
        if (pending.signal.aborted) return;
        if (isUnsupported(err)) setUnsupported(true);
        else setError(errorText(err, "Could not load agent proposals."));
      } finally {
        pending = undefined;
      }
    }
    void refresh();
    let timer = 0;
    const unsubscribe = live.subscribe(() => {
      if (!timer)
        timer = window.setTimeout(() => {
          timer = 0;
          void refresh();
        }, 1200);
    });
    // The live stream can stay quiet while another operator reviews a proposal.
    const poll = window.setInterval(() => void refresh(), 30000);
    const onVisible = () => {
      if (!document.hidden) void refresh();
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      document.removeEventListener("visibilitychange", onVisible);
      unsubscribe();
      pending?.abort();
      window.clearInterval(poll);
      window.clearTimeout(timer);
    };
  }, [live, revision, unsupported]);
  if (unsupported) return null;
  return (
    <>
      <ErrorAlert error={error} />
      {list.length > 0 && (
        <section className="proposal-inbox" aria-label="Agent proposals">
          <h2>Proposed by agents ({list.length})</h2>
          {list.map((p) => (
            <ProposalCard key={p.proposal_id} p={p} {...props} />
          ))}
        </section>
      )}
    </>
  );
}
