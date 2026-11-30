import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { Clock, Pause, Play, Plus, Trash2, X } from 'lucide-react';
import type { ExecutionMode, ScheduledJob } from '../types/agent';
import { useModalAccessibility } from '../hooks/useModalAccessibility';

interface SchedulesModalProps {
  open: boolean;
  onClose: () => void;
  workspaceCwd?: string;
  onOpenSession?: (sessionId: string) => void;
}

export function SchedulesModal({
  open,
  onClose,
  workspaceCwd = '',
  onOpenSession,
}: SchedulesModalProps) {
  const [jobs, setJobs] = useState<ScheduledJob[]>([]);
  const [paused, setPaused] = useState(false);
  const [loading, setLoading] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const [name, setName] = useState('');
  const [scheduleKind, setScheduleKind] = useState<'cron' | 'once'>('cron');
  const [cronExpr, setCronExpr] = useState('0 9 * * 1-5');
  const [runAtLocal, setRunAtLocal] = useState('');
  const [prompt, setPrompt] = useState('');
  const [executionMode, setExecutionMode] = useState<ExecutionMode>('default');

  const dialogRef = useModalAccessibility<HTMLElement>(open, onClose);

  const loadAll = async () => {
    setLoading(true);
    setError(null);
    try {
      const [loadedJobs, isPaused] = await Promise.all([
        invoke<ScheduledJob[]>('list_schedules'),
        invoke<boolean>('get_scheduler_paused'),
      ]);
      setJobs(Array.isArray(loadedJobs) ? loadedJobs : []);
      setPaused(Boolean(isPaused));
    } catch (err) {
      setError(String(err));
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    if (!open) return;
    void loadAll();
    let unlistenFn: (() => void) | null = null;
    let disposed = false;
    try {
      void Promise.resolve(listen('aether:schedule-updated', () => {
        void loadAll();
      }))
        .then((fn) => {
          if (disposed) fn();
          else unlistenFn = fn;
        })
        .catch(() => undefined);
    } catch {
      // Ignore outside Tauri runtime (e.g. unit tests without mocked event API).
    }
    return () => {
      disposed = true;
      unlistenFn?.();
    };
  }, [open]);

  if (!open) return null;

  const handleCreate = async (e: React.FormEvent) => {
    e.preventDefault();
    if (busy) return;
    setError(null);
    if (!name.trim() || !prompt.trim()) {
      setError('Schedule name and prompt are required.');
      return;
    }
    const runAtMs =
      scheduleKind === 'once' && runAtLocal ? new Date(runAtLocal).getTime() : null;
    if (scheduleKind === 'once' && (!runAtMs || Number.isNaN(runAtMs))) {
      setError('Choose a valid date/time for a one-shot schedule.');
      return;
    }
    if (scheduleKind === 'once' && runAtMs! <= Date.now()) {
      setError('One-shot schedule time must be in the future.');
      return;
    }
    setBusy(true);
    try {
      await invoke('create_schedule', {
        job: {
          id: '',
          name: name.trim(),
          scheduleKind,
          cronExpr: scheduleKind === 'cron' ? cronExpr.trim() : null,
          runAtMs,
          prompt: prompt.trim(),
          workspaceCwd,
          providerId: null,
          executionMode,
          enabled: true,
        },
      });
      setName('');
      setPrompt('');
      setRunAtLocal('');
      await loadAll();
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
    }
  };

  const handleToggle = async (job: ScheduledJob) => {
    if (busy) return;
    setBusy(true);
    try {
      await invoke('toggle_schedule', { id: job.id, enabled: !job.enabled });
      await loadAll();
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
    }
  };

  const handleDelete = async (id: string) => {
    if (busy) return;
    setBusy(true);
    try {
      await invoke('delete_schedule', { id });
      await loadAll();
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
    }
  };

  const handleRunNow = async (id: string) => {
    if (busy) return;
    setBusy(true);
    try {
      const sessionId = await invoke<string>('run_schedule_now', { id });
      await loadAll();
      if (sessionId && onOpenSession) {
        onOpenSession(sessionId);
        onClose();
      }
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
    }
  };

  const handleTogglePauseAll = async () => {
    if (busy) return;
    setBusy(true);
    try {
      const next = await invoke<boolean>('set_scheduler_paused', { paused: !paused });
      setPaused(next);
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div
      className="ui-overlay-enter fixed inset-0 z-50 flex items-center justify-center bg-black/70 p-4"
      onMouseDown={(e) => { if (e.target === e.currentTarget) onClose(); }}
    >
      <section
        ref={dialogRef}
        tabIndex={-1}
        role="dialog"
        aria-modal="true"
        aria-label="Scheduled Tasks"
        className="ui-panel-enter flex max-h-[90vh] w-full max-w-3xl flex-col overflow-hidden rounded-xl border border-[#30363d] bg-[#161b22] text-[#e6edf3] shadow-lg"
      >
        <header className="flex items-center justify-between border-b border-[#30363d] bg-[#0d1117] px-4 py-3">
          <div className="flex items-center gap-2">
            <Clock size={16} className="text-[#58a6ff]" />
            <div>
              <h2 className="text-sm font-semibold">Scheduled Automations</h2>
              <p className="text-[11px] text-[#8b949e]">
                Cron and one-shot background runs (fail-closed on actions requiring approval unless set to Turbo).
              </p>
            </div>
          </div>
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={() => void handleTogglePauseAll()}
              className="toolbar-button text-xs flex items-center gap-1"
            >
              {paused ? <Play size={12} /> : <Pause size={12} />}
              {paused ? 'Resume scheduler' : 'Pause scheduler'}
            </button>
            <button type="button" className="icon-button" onClick={onClose} aria-label="Close schedules">
              <X size={16} />
            </button>
          </div>
        </header>

        <div className="min-h-0 flex-1 space-y-4 overflow-y-auto p-5">
          {error && (
            <div className="rounded border border-[#da3633] bg-[#0d1117] px-3 py-2 text-xs text-[#f85149]">
              {error}
            </div>
          )}

          <form onSubmit={(e) => void handleCreate(e)} className="space-y-3 rounded-lg border border-[#30363d] bg-[#0d1117] p-3">
            <h3 className="text-xs font-semibold">New Schedule</h3>
            <div className="grid grid-cols-1 sm:grid-cols-3 gap-2.5">
              <label className="settings-label">
                Name
                <input
                  className="settings-input text-xs"
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                  placeholder="Daily security check"
                />
              </label>
              <label className="settings-label">
                Type
                <select
                  className="settings-input text-xs"
                  value={scheduleKind}
                  onChange={(e) => setScheduleKind(e.target.value as 'cron' | 'once')}
                >
                  <option value="cron">Recurring (Cron)</option>
                  <option value="once">One-shot</option>
                </select>
              </label>
              {scheduleKind === 'cron' ? (
                <label className="settings-label">
                  Cron expression (local time)
                  <input
                    className="settings-input font-mono text-xs"
                    value={cronExpr}
                    onChange={(e) => setCronExpr(e.target.value)}
                    placeholder="0 9 * * 1-5"
                  />
                </label>
              ) : (
                <label className="settings-label">
                  Run at
                  <input
                    type="datetime-local"
                    className="settings-input text-xs"
                    value={runAtLocal}
                    onChange={(e) => setRunAtLocal(e.target.value)}
                  />
                </label>
              )}
            </div>
            <label className="settings-label">
              Prompt
              <textarea
                className="settings-input min-h-16 resize-y text-xs"
                value={prompt}
                onChange={(e) => setPrompt(e.target.value)}
                placeholder="Instructions the agent will run unattended..."
              />
            </label>
            <div className="flex flex-wrap items-center justify-between gap-2">
              <label className="flex items-center gap-2 text-xs text-[#8b949e]">
                Execution mode:
                <select
                  className="settings-input text-xs"
                  value={executionMode}
                  onChange={(e) => setExecutionMode(e.target.value as ExecutionMode)}
                >
                  <option value="default">Default (safe unattended)</option>
                  <option value="auto">Auto</option>
                  <option value="turbo">Turbo (unrestricted)</option>
                </select>
              </label>
              <button type="submit" className="primary-button text-xs">
                <Plus size={12} /> Create schedule
              </button>
            </div>
          </form>

          <div className="space-y-2">
            <h3 className="text-xs font-semibold">Configured Jobs ({jobs.length})</h3>
            {loading && <div className="text-xs text-[#8b949e]">Loading schedules…</div>}
            {!loading && jobs.length === 0 && (
              <div className="rounded-lg border border-dashed border-[#30363d] py-6 text-center text-xs text-[#6e7681]">
                No scheduled jobs yet
              </div>
            )}
            {jobs.map((job) => (
              <div key={job.id} className="rounded-lg border border-[#30363d] bg-[#0d1117] p-3 text-xs space-y-1.5">
                <div className="flex items-center justify-between gap-2">
                  <div className="flex items-center gap-2 min-w-0">
                    <input
                      type="checkbox"
                      checked={job.enabled}
                      onChange={() => void handleToggle(job)}
                      className="accent-[#58a6ff]"
                      aria-label={`Enable ${job.name}`}
                    />
                    <span className="truncate font-semibold">{job.name}</span>
                    <span className="rounded bg-[#21262d] px-1.5 py-0.5 font-mono text-[10px] text-[#8b949e]">
                      {job.scheduleKind === 'cron' ? job.cronExpr : 'once'}
                    </span>
                    <span className="rounded bg-[#21262d] px-1.5 py-0.5 font-mono text-[10px] text-[#8b949e]">
                      {job.executionMode}
                    </span>
                  </div>
                  <div className="flex items-center gap-1.5 shrink-0">
                    <button type="button" onClick={() => void handleRunNow(job.id)} className="toolbar-button text-[11px]">
                      <Play size={11} /> Run now
                    </button>
                    <button type="button" onClick={() => void handleDelete(job.id)} className="icon-button text-[#f85149]" aria-label={`Delete ${job.name}`}>
                      <Trash2 size={13} />
                    </button>
                  </div>
                </div>
                <p className="text-[11px] text-[#8b949e] line-clamp-2">{job.prompt}</p>
                <div className="flex flex-wrap items-center gap-3 text-[10px] text-[#6e7681]">
                  <span>Next: {job.nextRunAt ? new Date(job.nextRunAt).toLocaleString() : '—'}</span>
                  <span>Last: {job.lastStatus ?? 'never run'}</span>
                  {job.lastSessionId && onOpenSession && (
                    <button
                      type="button"
                      onClick={() => { onOpenSession(job.lastSessionId!); onClose(); }}
                      className="text-[#58a6ff] hover:underline"
                    >
                      Open transcript
                    </button>
                  )}
                </div>
              </div>
            ))}
          </div>
        </div>
      </section>
    </div>
  );
}
