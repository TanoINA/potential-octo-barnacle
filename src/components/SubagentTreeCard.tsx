import { useState } from 'react';
import { Ban, Bot, Check, CheckCircle2, ChevronDown, ChevronRight, FileCode2, GitBranch, Loader2, Trash2, XCircle } from 'lucide-react';
import type { SubagentProgress } from '../types/agent';

interface SubagentTreeCardProps {
  subagents: SubagentProgress[];
  onSelectArtifact?: (artifactId: string) => void;
  onApplyWorktree?: (worktreePath: string, branch: string) => Promise<string | void>;
  onDiscardWorktree?: (worktreePath: string, branch: string) => Promise<void>;
}

export function SubagentTreeCard({ subagents, onSelectArtifact, onApplyWorktree, onDiscardWorktree }: SubagentTreeCardProps) {
  const [expanded, setExpanded] = useState(false);
  const [wtStates, setWtStates] = useState<Record<string, { busy?: boolean; message?: string; resolved?: boolean }>>({});

  if (!subagents || subagents.length === 0) return null;

  const runningCount = subagents.filter((s) => s.status === 'running').length;
  const completedCount = subagents.filter((s) => s.status === 'completed').length;
  const failedCount = subagents.filter((s) => s.status === 'error' || s.status === 'failed').length;
  const cancelledCount = subagents.filter((s) => s.status === 'cancelled').length;

  return (
    <div
      className="mx-auto mb-3 w-full max-w-3xl overflow-hidden rounded-xl border border-[#30363d] bg-[#161b22]/90 shadow-md backdrop-blur-sm transition-all"
      data-testid="subagent-tree-card"
    >
      <header
        onClick={() => setExpanded((prev) => !prev)}
        className="flex cursor-pointer items-center justify-between border-b border-[#30363d]/60 bg-[#161b22] px-3.5 py-2 select-none hover:bg-[#21262d]/70 transition-colors"
      >
        <div className="flex items-center gap-2">
          <Bot size={14} className="text-[#58a6ff]" />
          <span className="text-xs font-semibold text-[#e6edf3]">Subagent Tasks</span>
          <span className="rounded-full bg-[#30363d] px-2 py-0.5 text-[10px] font-mono text-[#8b949e]">
            {completedCount}/{subagents.length} done
            {failedCount > 0 && <span className="text-[#f85149]">{` · ${failedCount} failed`}</span>}
            {cancelledCount > 0 && ` · ${cancelledCount} cancelled`}
          </span>
          {runningCount > 0 && (
            <span className="flex items-center gap-1 rounded-full bg-[#f0883e]/15 px-2 py-0.5 text-[10px] font-medium text-[#f0883e]">
              <Loader2 size={10} className="animate-spin" />
              <span>{runningCount} active</span>
            </span>
          )}
        </div>
        <button
          type="button"
          className="text-[#8b949e] hover:text-[#e6edf3]"
          aria-label={expanded ? 'Collapse subagents' : 'Expand subagents'}
        >
          {expanded ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
        </button>
      </header>

      {expanded && (
        <div className="max-h-[min(380px,45vh)] overflow-y-auto overscroll-contain p-3 space-y-2.5 select-text">
          {subagents.map((sub) => {
            const isRunning = sub.status === 'running';
            const isCompleted = sub.status === 'completed';
            const isCancelled = sub.status === 'cancelled';
            const durationMs = (sub.completedAt || Date.now()) - sub.startedAt;
            const durationSec = Math.max(1, Math.round(durationMs / 1000));

            return (
              <div
                key={sub.id}
                className="relative flex items-start gap-3 rounded-lg border border-[#30363d]/50 bg-[#0d1117] p-2.5 transition-colors hover:border-[#30363d]"
              >
                <div className="mt-0.5 shrink-0">
                  {isRunning ? (
                    <Loader2 size={14} className="animate-spin text-[#f0883e]" />
                  ) : isCompleted ? (
                    <CheckCircle2 size={14} className="text-[#3fb950]" />
                  ) : isCancelled ? (
                    <Ban size={14} className="text-[#8b949e]" />
                  ) : (
                    <XCircle size={14} className="text-[#f85149]" />
                  )}
                </div>

                <div className="min-w-0 flex-1">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <span className="text-xs font-semibold text-[#f0f6fc]">{sub.role}</span>
                    <span className="font-mono text-[10px] text-[#8b949e]">
                      {isCancelled && <span className="mr-1.5 text-[#8b949e] font-sans font-medium">cancelled</span>}
                      {durationSec}s
                    </span>
                  </div>

                  <p className="mt-1 text-[11px] leading-relaxed text-[#8b949e]">{sub.task}</p>

                  {sub.summary && (
                    <div className="mt-1.5 max-h-40 overflow-y-auto rounded bg-[#161b22] px-2.5 py-1.5 font-mono text-[10px] leading-relaxed text-[#c9d1d9] border border-[#30363d]/40 whitespace-pre-wrap select-text">
                      {sub.summary}
                    </div>
                  )}

                  {sub.artifactId && onSelectArtifact && (
                    <button
                      type="button"
                      onClick={() => onSelectArtifact(sub.artifactId!)}
                      className="mt-2 inline-flex items-center gap-1.5 rounded border border-[#30363d] bg-[#161b22] px-2 py-0.5 text-[10px] font-medium text-[#58a6ff] hover:bg-[#21262d] transition-colors"
                    >
                      <FileCode2 size={11} />
                      <span>View Generated Artifact</span>
                    </button>
                  )}

                  {sub.worktreePath && sub.worktreeBranch && !wtStates[sub.id]?.resolved && (
                    <div className="mt-2 flex flex-wrap items-center gap-1.5 text-[10px]">
                      <span className="inline-flex items-center gap-1 rounded border border-[#30363d] bg-[#161b22] px-1.5 py-0.5 font-mono text-[#8b949e]">
                        <GitBranch size={10} />
                        {sub.worktreeBranch} ({sub.filesChangedCount ?? 0} files)
                      </span>
                      {isCompleted && onApplyWorktree && (
                        <button
                          type="button"
                          disabled={wtStates[sub.id]?.busy}
                          onClick={() => {
                            setWtStates((p) => ({ ...p, [sub.id]: { busy: true } }));
                            void onApplyWorktree(sub.worktreePath!, sub.worktreeBranch!)
                              .then((msg) => {
                                setWtStates((p) => ({ ...p, [sub.id]: { resolved: true, message: typeof msg === 'string' ? msg : 'Applied to workspace' } }));
                              })
                              .catch((err) => setWtStates((p) => ({ ...p, [sub.id]: { message: String(err) } })));
                          }}
                          className="inline-flex items-center gap-1 rounded border border-[#238636] bg-[#161b22] px-2 py-0.5 font-medium text-[#3fb950] hover:bg-[#21262d] disabled:opacity-40"
                        >
                          <Check size={10} /> Apply changes
                        </button>
                      )}
                      {!isRunning && onDiscardWorktree && (
                        <button
                          type="button"
                          disabled={wtStates[sub.id]?.busy}
                          onClick={() => {
                            setWtStates((p) => ({ ...p, [sub.id]: { busy: true } }));
                            void onDiscardWorktree(sub.worktreePath!, sub.worktreeBranch!)
                              .then(() => {
                                setWtStates((p) => ({ ...p, [sub.id]: { resolved: true, message: 'Discarded worktree' } }));
                              })
                              .catch((err) => setWtStates((p) => ({ ...p, [sub.id]: { message: String(err) } })));
                          }}
                          className="inline-flex items-center gap-1 rounded border border-[#da3633] bg-[#161b22] px-2 py-0.5 font-medium text-[#f85149] hover:bg-[#21262d] disabled:opacity-40"
                        >
                          <Trash2 size={10} /> Discard
                        </button>
                      )}
                    </div>
                  )}
                  {wtStates[sub.id]?.message && (
                    <p className="mt-1 text-[10px] text-[#8b949e]">{wtStates[sub.id].message}</p>
                  )}
                </div>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
