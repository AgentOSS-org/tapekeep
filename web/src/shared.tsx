import { type ReactNode, useCallback, useEffect, useRef, useState } from "react";
import { type StreamEvent, fetchMe, isUnreachable } from "./api";
import type { Tone } from "./format";

export const RECONNECT_MS = 5000;

// why: a server without the stream is read again on a timer, and the views treat that tick like any other news
export type LiveEvent = StreamEvent | { readonly type: "poll" };

export interface LiveFeed {
  readonly subscribe: (listener: (event: LiveEvent) => void) => () => void;
}

export type AlertMessage = string | { readonly message: string; readonly hint: string };

export interface ActionError {
  readonly id: string;
  readonly message: AlertMessage;
}

function readable(value: unknown): string {
  if (typeof value !== "string") return "";
  const text = value.trim();
  if (/^(?:\[|\{|Traceback |<!doctype |<html)/i.test(text)) return "";
  return text.split(/\n\s*(?:at |stack backtrace:|Traceback )/i)[0]!.trim();
}

export function errorText(err: unknown, fallback: string): AlertMessage {
  if (!(err instanceof Error) || err instanceof SyntaxError) return fallback;
  const message = readable(err.message) || fallback;
  const hint = "hint" in err ? readable(err.hint) : "";
  return hint && hint !== message ? { message, hint } : message;
}

export function ErrorAlert({
  error,
  className = "",
}: {
  readonly error: AlertMessage | null;
  readonly className?: string;
}) {
  if (!error) return null;
  return (
    <div className={`alert alert-danger error-alert ${className}`} role="alert">
      {typeof error === "string" ? error : (
        <>
          <div>{error.message}</div>
          <div className="error-hint">{error.hint}</div>
        </>
      )}
    </div>
  );
}

export function useReconnect(
  offline: boolean,
  setOffline: (offline: boolean) => void,
  retry: () => void,
) {
  useEffect(() => {
    if (!offline) return;
    let stopped = false;
    let timer = 0;
    const wait = () => {
      timer = window.setTimeout(() => void check(), RECONNECT_MS);
    };
    const check = async () => {
      const reachable = await fetchMe().then(
        () => true,
        (err: unknown) => !isUnreachable(err),
      );
      if (stopped) return;
      if (reachable) {
        setOffline(false);
        retry();
      } else {
        wait();
      }
    };
    wait();
    return () => {
      stopped = true;
      window.clearTimeout(timer);
    };
  }, [offline, setOffline, retry]);
}

export function downloadBlob(filename: string, blob: Blob): void {
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  link.download = filename;
  document.body.appendChild(link);
  link.click();
  link.remove();
  window.setTimeout(() => URL.revokeObjectURL(url), 1000);
}

export async function copyTextToClipboard(text: string): Promise<boolean> {
  if (typeof navigator !== "undefined" && navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // why: fall back to textarea selection when Clipboard API is blocked on plain-HTTP VPC origins
    }
  }
  const ta = document.createElement("textarea");
  ta.value = text;
  ta.setAttribute("readonly", "");
  ta.className = "sr-copy-buf";
  document.body.appendChild(ta);
  const prevFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  ta.focus();
  ta.select();
  let ok = false;
  try {
    ok = document.execCommand("copy");
  } catch {
    ok = false;
  } finally {
    document.body.removeChild(ta);
    prevFocus?.focus();
  }
  return ok;
}

// why: the list and waterfall shortcuts are single letters, and they must not fire behind an open drawer or dialog
export function overlayOpen(): boolean {
  return document.querySelector(".overlay") !== null;
}

export function Pill({
  tone = "plain",
  title,
  children,
}: {
  readonly tone?: Tone;
  readonly title?: string;
  readonly children: ReactNode;
}) {
  return (
    <span className={tone === "plain" ? "pill" : `pill pill-${tone}`} title={title}>
      {children}
    </span>
  );
}

export function CopyButton({
  text,
  label = "Copy",
  className = "btn",
}: {
  readonly text: string;
  readonly label?: string;
  readonly className?: string;
}) {
  const [copied, setCopied] = useState(false);
  const timer = useRef(0);
  useEffect(() => () => window.clearTimeout(timer.current), []);
  const copy = async () => {
    if (!(await copyTextToClipboard(text))) return;
    setCopied(true);
    window.clearTimeout(timer.current);
    timer.current = window.setTimeout(() => setCopied(false), 1600);
  };
  return (
    <button type="button" className={className} onClick={() => void copy()}>
      {copied ? "Copied" : label}
    </button>
  );
}

export function CommandBar({ command, label }: { readonly command: string; readonly label: string }) {
  return (
    <div className="cmd-bar" aria-label={label}>
      <code className="cmd-bar-text" title={command}>
        <span className="cmd-bar-prompt" aria-hidden="true">
          ${" "}
        </span>
        {command}
      </code>
      <CopyButton text={command} className="btn cmd-bar-copy" />
    </div>
  );
}

export function PageHead({
  title,
  children,
  aside,
  stacked = false,
}: {
  readonly title: string;
  readonly children: ReactNode;
  readonly aside?: ReactNode;
  readonly stacked?: boolean;
}) {
  return (
    <div className={stacked ? "page-head page-head-stacked" : "page-head"}>
      <div className="page-head-text">
        <h1>{title}</h1>
        <p>{children}</p>
      </div>
      {aside ? <div className="page-head-aside">{aside}</div> : null}
    </div>
  );
}

export function UnsupportedNotice({
  feature,
  endpoint,
}: {
  readonly feature: string;
  readonly endpoint: string;
}) {
  return (
    <div className="notice" role="status">
      <strong>{feature} is not available on this server yet.</strong>
      <span>
        This tapekeepd does not support <code>{endpoint}</code> yet.
      </span>
    </div>
  );
}

function useOverlay(onClose: () => void) {
  const box = useRef<HTMLDivElement>(null);
  const close = useRef(onClose);
  useEffect(() => {
    close.current = onClose;
  });
  useEffect(() => {
    const before = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const first = box.current?.querySelector<HTMLElement>(
      "[data-initial-focus], input:not([type=radio]), textarea, select, button.btn-primary",
    );
    (first ?? box.current)?.focus();
    const onKey = (ev: KeyboardEvent) => {
      if (ev.key === "Escape") {
        ev.preventDefault();
        close.current();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("keydown", onKey);
      before?.focus();
    };
  }, []);
  return box;
}

interface OverlayProps {
  readonly title: string;
  readonly sub?: ReactNode;
  readonly onClose: () => void;
  readonly children: ReactNode;
  readonly footer?: ReactNode;
}

export function Drawer({ title, sub, onClose, children, footer }: OverlayProps) {
  const box = useOverlay(onClose);
  return (
    <div className="overlay overlay-drawer">
      <div className="overlay-scrim" onClick={onClose} aria-hidden="true" />
      <div className="side-drawer" role="dialog" aria-modal="true" aria-label={title} ref={box} tabIndex={-1}>
        <div className="overlay-head">
          <div>
            <strong>{title}</strong>
            {sub ? <div className="overlay-sub">{sub}</div> : null}
          </div>
          <button type="button" className="btn" onClick={onClose}>
            Close
          </button>
        </div>
        <div className="overlay-body">{children}</div>
        {footer ? <div className="overlay-foot">{footer}</div> : null}
      </div>
    </div>
  );
}

export function Modal({ title, sub, onClose, children, footer }: OverlayProps) {
  const box = useOverlay(onClose);
  return (
    <div className="overlay overlay-modal">
      <div className="overlay-scrim" onClick={onClose} aria-hidden="true" />
      <div className="modal-box" role="dialog" aria-modal="true" aria-label={title} ref={box} tabIndex={-1}>
        <div className="overlay-head">
          <div>
            <strong>{title}</strong>
            {sub ? <div className="overlay-sub">{sub}</div> : null}
          </div>
          <button type="button" className="btn" onClick={onClose}>
            Close
          </button>
        </div>
        <div className="overlay-body">{children}</div>
        {footer ? <div className="overlay-foot">{footer}</div> : null}
      </div>
    </div>
  );
}

interface ToastAction {
  readonly label: string;
  readonly run: () => void;
}

export interface ToastMessage {
  readonly action: ToastAction | undefined;
  readonly id: number;
  readonly text: string;
}

export type ShowToast = (text: string, action?: ToastAction) => void;

export function useToast(): { readonly toast: ToastMessage | null; readonly showToast: ShowToast } {
  const [toast, setToast] = useState<ToastMessage | null>(null);
  const timer = useRef(0);
  useEffect(() => () => window.clearTimeout(timer.current), []);
  const showToast = useCallback((text: string, action?: ToastAction) => {
    window.clearTimeout(timer.current);
    setToast({ id: Date.now(), text, action });
    timer.current = window.setTimeout(() => setToast(null), action ? 9000 : 3200);
  }, []);
  return { toast, showToast };
}

export function Toast({ toast }: { readonly toast: ToastMessage | null }) {
  return (
    <div className={toast ? "toast toast-show" : "toast"} role="status" aria-live="polite">
      {toast?.text ?? ""}
      {toast?.action && <button type="button" className="btn" onClick={toast.action.run}>{toast.action.label}</button>}
    </div>
  );
}

export function Field({
  label,
  hint,
  children,
}: {
  readonly label: string;
  readonly hint?: ReactNode;
  readonly children: ReactNode;
}) {
  return (
    <label className="form-field">
      <span className="form-label">{label}</span>
      {children}
      {hint ? <span className="form-hint">{hint}</span> : null}
    </label>
  );
}
