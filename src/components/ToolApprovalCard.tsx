import { useState } from 'react';
import { ShieldAlert, Check, X } from 'lucide-react';
import type { ToolApprovalDecision, ToolApprovalRequest } from '../types/agent';

interface ToolApprovalCardProps {
  request: ToolApprovalRequest;
  hasWorkspace: boolean;
  onRespond: (approvalId: string, decision: ToolApprovalDecision, note?: string) => void | Promise<void>;
}

export function ToolApprovalCard({ request, hasWorkspace, onRespond }: ToolApprovalCardProps) {
  const [note, setNote] = useState('');
  const [submitting, setSubmitting] = useState(false);

  const handleDecision = async (decision: ToolApprovalDecision) => {
    if (submitting) return;
    setSubmitting(true);
    try {
      await onRespond(request.approvalId, decision, note.trim() || undefined);
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div
      data-testid="tool-approval-card"
      className="mx-auto mb-2 w-full max-w-3xl rounded-xl border border-[var(--ui-warn-border)] bg-[var(--ui-bg-elevated)] p-3 shadow-sm ui-enter"
      role="region"
      aria-label={`Tool approval requested: ${request.toolName}`}
    >
      <div className="flex items-start justify-between gap-2">
        <div className="flex items-center gap-2 min-w-0">
          <ShieldAlert size={15} className="shrink-0 text-[var(--ui-amber)]" />
          <span className="truncate text-xs font-semibold text-[var(--ui-text-primary)]">
            {request.summary}
          </span>
          <span className="shrink-0 rounded border border-[var(--ui-warn-border)] bg-[var(--ui-warn-bg)] px-1.5 py-0.5 font-mono text-[10px] uppercase text-[var(--ui-amber)]">
            {request.riskLevel}
          </span>
          {request.isMcp && (
            <span className="shrink-0 rounded bg-[var(--ui-control-fill)] px-1.5 py-0.5 font-mono text-[10px] text-[var(--ui-text-tertiary)]">
              MCP
            </span>
          )}
        </div>
        <span className="shrink-0 font-mono text-[10px] text-[var(--ui-text-tertiary)]">
          {request.toolName}
        </span>
      </div>

      {request.detail && (
        <pre className="mt-2 max-h-28 overflow-auto rounded-lg border border-[var(--ui-stroke-tertiary)] bg-[var(--ui-bg-canvas)] px-2.5 py-1.5 font-mono text-[11px] leading-relaxed text-[var(--ui-text-secondary)] whitespace-pre-wrap break-all">
          {request.detail}
        </pre>
      )}

      <div className="mt-2.5 flex flex-wrap items-center gap-2">
        <input
          type="text"
          value={note}
          onChange={(e) => setNote(e.target.value)}
          placeholder="Optional note or reason if denying…"
          aria-label="Approval note"
          className="min-w-[180px] flex-1 rounded-md border border-[var(--ui-stroke-tertiary)] bg-[var(--ui-bg-canvas)] px-2.5 py-1 text-xs text-[var(--ui-text-primary)] placeholder:text-[var(--ui-text-quaternary)] focus:border-[var(--ui-accent)] focus:outline-none"
        />
        <div className="flex flex-wrap items-center gap-1.5">
          <button
            type="button"
            disabled={submitting}
            onClick={() => void handleDecision('allow_once')}
            className="flex items-center gap-1 rounded-md border border-[var(--ui-diff-add-border)] bg-[var(--ui-diff-add-bg)] px-2.5 py-1 text-[11px] font-medium text-[var(--ui-diff-add-text)] hover:opacity-90 disabled:opacity-50"
          >
            <Check size={12} /> Allow once
          </button>
          <button
            type="button"
            disabled={submitting}
            onClick={() => void handleDecision('allow_session')}
            className="rounded-md border border-[var(--ui-stroke-secondary)] bg-[var(--ui-control-fill)] px-2.5 py-1 text-[11px] font-medium text-[var(--ui-text-primary)] hover:bg-[var(--ui-control-fill-hover)] disabled:opacity-50"
          >
            Allow for session
          </button>
          {hasWorkspace && request.suggestedPattern && (
            <button
              type="button"
              disabled={submitting}
              onClick={() => void handleDecision('always_allow_workspace')}
              className="rounded-md border border-[var(--ui-accent-border)] bg-[var(--ui-control-fill)] px-2.5 py-1 text-[11px] font-medium text-[var(--ui-accent)] hover:bg-[var(--ui-control-fill-hover)] disabled:opacity-50"
              title={`Save rule "${request.suggestedPattern}" to .aether-agent/project.json`}
            >
              Always allow ({request.suggestedPattern})
            </button>
          )}
          <button
            type="button"
            disabled={submitting}
            onClick={() => void handleDecision('deny')}
            className="flex items-center gap-1 rounded-md border border-[var(--ui-diff-remove-border)] bg-[var(--ui-diff-remove-bg)] px-2.5 py-1 text-[11px] font-medium text-[var(--ui-diff-remove-text)] hover:opacity-90 disabled:opacity-50"
          >
            <X size={12} /> Deny
          </button>
        </div>
      </div>
    </div>
  );
}
