import { formatUsd, isNumber } from "./format";

interface CostProps {
  readonly record: {
    readonly cost_usd?: number | null;
    readonly cost_estimated?: boolean;
  };
  readonly detail?: boolean;
}

export function Cost({ record, detail }: CostProps) {
  if (!isNumber(record.cost_usd)) return <>-</>;
  const estimated = record.cost_estimated === true;
  const title = estimated
    ? "Estimated from API list prices (2026-12-22) for known models; actual billed cost may differ."
    : "Reported by OTLP / SDK telemetry.";
  return (
    <span title={title}>
      {estimated ? "~" : ""}{formatUsd(record.cost_usd)}
      {estimated && detail ? <> <span className="cost-est">est.</span></> : null}
    </span>
  );
}
