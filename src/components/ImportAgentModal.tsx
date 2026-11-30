import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { AlertTriangle, Check, Download, ShieldAlert, X } from 'lucide-react';
import type { ImportApplyReport, ImportCandidate, ImportScanResult } from '../types/agent';
import { useModalAccessibility } from '../hooks/useModalAccessibility';

interface ImportAgentModalProps {
  open: boolean;
  workspaceCwd?: string;
  onClose: () => void;
  onImported?: (report: ImportApplyReport) => void | Promise<void>;
}

export function ImportAgentModal({
  open,
  workspaceCwd = '',
  onClose,
  onImported,
}: ImportAgentModalProps) {
  const [candidates, setCandidates] = useState<ImportCandidate[]>([]);
  const [warnings, setWarnings] = useState<string[]>([]);
  const [selectedIds, setSelectedIds] = useState<Record<string, boolean>>({});
  const [overwriteConflicts, setOverwriteConflicts] = useState(false);
  const [loading, setLoading] = useState(false);
  const [applying, setApplying] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [report, setReport] = useState<ImportApplyReport | null>(null);

  const dialogRef = useModalAccessibility<HTMLElement>(open, () => {
    if (!applying) onClose();
  });

  const scanConfigs = async (isActive: () => boolean = () => true) => {
    setLoading(true);
    setError(null);
    try {
      const res = await invoke<ImportScanResult>('scan_external_agent_configs', {
        workspaceCwd: workspaceCwd || null,
      });
      if (!isActive()) return;
      const list = Array.isArray(res?.candidates) ? res.candidates : [];
      setCandidates(list);
      setWarnings(Array.isArray(res?.warnings) ? res.warnings : []);
      setSelectedIds(Object.fromEntries(list.map((c) => [c.id, !c.conflict])));
    } catch (err) {
      if (isActive()) setError(String(err));
    } finally {
      if (isActive()) setLoading(false);
    }
  };

  useEffect(() => {
    if (!open) return;
    let active = true;
    setReport(null);
    void scanConfigs(() => active);
    return () => {
      active = false;
    };
  }, [open, workspaceCwd]); // eslint-disable-line react-hooks/exhaustive-deps

  if (!open) return null;

  const chosenIds = candidates.filter((c) => selectedIds[c.id]).map((c) => c.id);

  const handleApply = async () => {
    if (chosenIds.length === 0) return;
    setApplying(true);
    setError(null);
    try {
      const res = await invoke<ImportApplyReport>('apply_external_agent_imports', {
        workspaceCwd: workspaceCwd || null,
        selectedIds: chosenIds,
        overwriteConflicts,
      });
      setReport(res);
      await onImported?.(res);
      await scanConfigs();
    } catch (err) {
      setError(String(err));
    } finally {
      setApplying(false);
    }
  };

  return (
    <div
      className="ui-overlay-enter fixed inset-0 z-50 flex items-center justify-center bg-black/70 p-4"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget && !applying) onClose();
      }}
    >
      <section
        ref={dialogRef}
        tabIndex={-1}
        role="dialog"
        aria-modal="true"
        aria-label="Import from other agents"
        className="ui-panel-enter flex max-h-[88vh] w-full max-w-3xl flex-col overflow-hidden rounded-xl border border-[#30363d] bg-[#161b22] text-[#e6edf3] shadow-lg"
      >
        <header className="flex items-center justify-between border-b border-[#30363d] bg-[#0d1117] px-4 py-3">
          <div className="flex items-center gap-2">
            <Download size={16} className="text-[#58a6ff]" />
            <div>
              <h2 className="text-sm font-semibold">Import from Other Agents</h2>
              <p className="text-[11px] text-[#8b949e]">
                Dry-run scan of Hermes, Claude Code, Cursor, Codex, and Antigravity configs (API keys/secrets are redacted).
              </p>
            </div>
          </div>
          <button
            type="button"
            className="icon-button"
            onClick={onClose}
            disabled={applying}
            aria-label="Close importer"
          >
            <X size={16} />
          </button>
        </header>

        <div className="min-h-0 flex-1 space-y-3 overflow-y-auto p-5 text-xs">
          {error && (
            <div className="rounded border border-[#da3633] bg-[#0d1117] px-3 py-2 text-[#f85149]">
              {error}
            </div>
          )}

          {warnings.length > 0 && (
            <div className="rounded border border-[#9e6a03] bg-[#0d1117] px-3 py-2 text-[#d29922] space-y-1">
              <div className="font-semibold">Scan warnings</div>
              {warnings.map((w, idx) => (
                <div key={idx}>{w}</div>
              ))}
            </div>
          )}

          {report && (
            <div className="rounded-lg border border-[#238636] bg-[#0d1117] p-3 space-y-1">
              <div className="font-semibold text-[#3fb950]">
                Imported {report.imported.length} item{report.imported.length === 1 ? '' : 's'}
                {report.skipped.length > 0 ? ` · Skipped ${report.skipped.length}` : ''}
                {report.errors.length > 0 ? ` · Errors ${report.errors.length}` : ''}
              </div>
              {report.errors.length > 0 && (
                <div className="text-[#f85149]">{report.errors.join('; ')}</div>
              )}
            </div>
          )}

          {loading ? (
            <div className="py-8 text-center text-[#8b949e]">Scanning local agent configs…</div>
          ) : candidates.length === 0 ? (
            <div className="rounded-lg border border-dashed border-[#30363d] py-8 text-center text-[#8b949e]">
              No importable rules, skills, or MCP configs discovered in standard directories.
            </div>
          ) : (
            <div className="space-y-2">
              {candidates.map((item) => (
                <label
                  key={item.id}
                  className="flex items-start gap-2.5 rounded-lg border border-[#30363d] bg-[#0d1117] p-3 cursor-pointer hover:border-[#58a6ff]"
                >
                  <input
                    type="checkbox"
                    checked={Boolean(selectedIds[item.id])}
                    onChange={(e) =>
                      setSelectedIds((prev) => ({ ...prev, [item.id]: e.target.checked }))
                    }
                    className="mt-0.5 accent-[#58a6ff]"
                  />
                  <div className="min-w-0 flex-1 space-y-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="font-semibold text-[#e6edf3]">{item.name}</span>
                      <span className="rounded bg-[#21262d] px-1.5 py-0.5 font-mono text-[10px] uppercase text-[#58a6ff]">
                        {item.source}
                      </span>
                      <span className="rounded bg-[#21262d] px-1.5 py-0.5 font-mono text-[10px] text-[#8b949e]">
                        {item.kind}
                      </span>
                      {item.conflict && (
                        <span className="inline-flex items-center gap-1 rounded bg-[#3b2e13] px-1.5 py-0.5 text-[10px] text-[#d29922]">
                          <AlertTriangle size={10} /> conflict
                        </span>
                      )}
                      {item.redactedSecretsCount > 0 && (
                        <span className="inline-flex items-center gap-1 rounded bg-[#21262d] px-1.5 py-0.5 text-[10px] text-[#8b949e]">
                          <ShieldAlert size={10} /> {item.redactedSecretsCount} secret{item.redactedSecretsCount === 1 ? '' : 's'} stripped
                        </span>
                      )}
                    </div>
                    <p className="truncate font-mono text-[10px] text-[#6e7681]">
                      {item.sourcePath} → {item.targetPath}
                    </p>
                    <p className="line-clamp-2 text-[11px] text-[#8b949e]">{item.preview}</p>
                  </div>
                </label>
              ))}
            </div>
          )}
        </div>

        <footer className="flex flex-wrap items-center justify-between gap-3 border-t border-[#30363d] bg-[#0d1117] px-4 py-3 text-xs">
          <label className="flex items-center gap-2 text-[#8b949e]">
            <input
              type="checkbox"
              checked={overwriteConflicts}
              onChange={(e) => setOverwriteConflicts(e.target.checked)}
              className="accent-[#58a6ff]"
            />
            Overwrite existing files on conflict
          </label>
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={onClose}
              disabled={applying}
              className="toolbar-button"
            >
              Close
            </button>
            <button
              type="button"
              onClick={() => void handleApply()}
              disabled={applying || loading || chosenIds.length === 0}
              className="primary-button flex items-center gap-1.5 disabled:opacity-40"
            >
              <Check size={13} />
              {applying ? 'Importing…' : `Import selected (${chosenIds.length})`}
            </button>
          </div>
        </footer>
      </section>
    </div>
  );
}
