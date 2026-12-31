import { type ReactNode, useId, useRef } from "react";

interface ColHelpProps {
  readonly label: string;
  readonly tip: string;
  readonly onSort?: () => void;
  readonly children?: ReactNode;
}

export function ColHelp({ label, tip, onSort, children }: ColHelpProps) {
  const id = useId();
  const hint = useRef<HTMLSpanElement>(null);
  const show = () => hint.current?.showPopover?.();
  const hide = () => hint.current?.hidePopover?.();

  return (
    <span
      className="col-help"
      onMouseEnter={show}
      onMouseLeave={(event) => {
        if (!event.currentTarget.matches(":focus-within")) hide();
      }}
    >
      <button
        type="button"
        className={onSort ? "col-trigger th-sort" : "col-trigger"}
        aria-describedby={id}
        onFocus={show}
        onBlur={hide}
        onClick={onSort ?? show}
      >
        {label}
        <span className="col-cue" aria-hidden="true">?</span>
        {children}
      </button>
      <span ref={hint} id={id} className="col-tip" role="tooltip" popover="hint">
        {tip}
      </span>
    </span>
  );
}
