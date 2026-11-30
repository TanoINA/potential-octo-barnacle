import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { SubagentTreeCard } from './SubagentTreeCard';
import type { SubagentProgress } from '../types/agent';

const worktreeSubagent: SubagentProgress = {
  id: 'sub-1',
  role: 'Backend Worker',
  task: 'Implement helper',
  status: 'completed',
  startedAt: Date.now() - 3000,
  completedAt: Date.now(),
  summary: 'Done',
  worktreePath: 'D:/repo/.aether-worktrees/sub-1',
  worktreeBranch: 'subagent/worker-1',
  filesChangedCount: 3,
};

describe('SubagentTreeCard worktree actions', () => {
  it('shows worktree badge and invokes Apply changes callback', async () => {
    const onApplyWorktree = vi.fn().mockResolvedValue('Applied 3 files');
    render(<SubagentTreeCard subagents={[worktreeSubagent]} onApplyWorktree={onApplyWorktree} />);

    fireEvent.click(screen.getByText('Subagent Tasks'));
    expect(screen.getByText(/subagent\/worker-1 \(3 files\)/)).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: 'Apply changes' }));
    await waitFor(() =>
      expect(onApplyWorktree).toHaveBeenCalledWith('D:/repo/.aether-worktrees/sub-1', 'subagent/worker-1'),
    );
    expect(await screen.findByText('Applied 3 files')).toBeTruthy();
  });

  it('invokes Discard callback cleanly', async () => {
    const onDiscardWorktree = vi.fn().mockResolvedValue(undefined);
    render(<SubagentTreeCard subagents={[worktreeSubagent]} onDiscardWorktree={onDiscardWorktree} />);

    fireEvent.click(screen.getByText('Subagent Tasks'));
    fireEvent.click(screen.getByRole('button', { name: 'Discard' }));

    await waitFor(() =>
      expect(onDiscardWorktree).toHaveBeenCalledWith('D:/repo/.aether-worktrees/sub-1', 'subagent/worker-1'),
    );
    expect(await screen.findByText('Discarded worktree')).toBeTruthy();
  });

  it('exposes Discard (without Apply) for failed subagents that left a worktree behind', async () => {
    const failedSub: SubagentProgress = { ...worktreeSubagent, id: 'sub-fail', status: 'failed' };
    const onDiscardWorktree = vi.fn().mockResolvedValue(undefined);
    render(
      <SubagentTreeCard
        subagents={[failedSub]}
        onApplyWorktree={vi.fn()}
        onDiscardWorktree={onDiscardWorktree}
      />,
    );

    fireEvent.click(screen.getByText('Subagent Tasks'));
    expect(screen.queryByRole('button', { name: 'Apply changes' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Discard' }));
    await waitFor(() =>
      expect(onDiscardWorktree).toHaveBeenCalledWith('D:/repo/.aether-worktrees/sub-1', 'subagent/worker-1'),
    );
  });
});
