import type { StoredEvent } from "./api";
import { type Finding, secretMarkers, severityTone } from "./signals";
import { Pill } from "./shared";

export function Flag() {
  return (
    <svg width="12" height="12" viewBox="0 0 12 12" aria-hidden="true">
      <path d="M2 11V1H10L8 4L10 7H2" fill="none" stroke="currentColor" strokeWidth="1.4" />
    </svg>
  );
}

export function FindingRow({
  finding: f,
  event,
  onJump,
  onFilter,
  count,
}: {
  finding: Finding;
  event?: StoredEvent;
  onJump?: (id: string) => void;
  onFilter?: () => void;
  count?: number;
}) {
  const { signal_name: name, severity } = f.hit;
  const first = f.events[0];
  const tone = severityTone(severity);
  return (
    <article className={`finding finding-${tone} ${event ? "finding-inline" : ""}`}>
      <div className="finding-copy">
        <div className="finding-line">
          <Pill tone={tone}>
            <Flag /> {severity}
          </Pill>
          <strong>
            {event ? "Flagged by " : ""}
            {name}
          </strong>
          <span>{f.reason}</span>
        </div>
        <div className="finding-line">
          {f.evidence.map((label, i) => (
            <code key={i}>{label}</code>
          ))}
          {f.secret && event && secretMarkers(event.text_body).map((m) => <code key={m}>{m}</code>)}
          {f.secret && <span>Rotate exposed keys. Masking protects the stored copy only.</span>}
        </div>
      </div>
      {!event &&
        (first ? (
          <div className="bar-group">
            <button type="button" className="btn btn-active" onClick={() => onJump?.(first.event_uid)}>
              Jump to #{String(first.seq_num).padStart(2, "0")}
            </button>
            <button type="button" className="btn" onClick={onFilter}>
              Show only flagged ({count})
            </button>
          </div>
        ) : (
          <span className="muted">Whole trace</span>
        ))}
    </article>
  );
}
