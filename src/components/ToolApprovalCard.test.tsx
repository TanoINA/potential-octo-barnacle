import { render, screen, fireEvent } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { ToolApprovalCard } from './ToolApprovalCard';
import type { ToolApprovalRequest } from '../types/agent';

const sampleRequest: ToolApprovalRequest = {
  runId: 'run-1',
  sessionId: 'sess-1',
  approvalId: 'apr-1',
  toolName: 'run_command',
  summary: 'Approve destructive command',
  detail: 'git reset --hard HEAD~1',
  riskLevel: 'high',
  suggestedPattern: 'git reset *',
  isMcp: false,
};

describe('ToolApprovalCard', () => {
  it('renders command detail and submits approval decisions', () => {
    const onRespond = vi.fn();
    render(<ToolApprovalCard request={sampleRequest} hasWorkspace={true} onRespond={onRespond} />);

    expect(screen.getByText('Approve destructive command')).toBeTruthy();
    expect(screen.getByText('git reset --hard HEAD~1')).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: /Allow once/i }));
    expect(onRespond).toHaveBeenLastCalledWith('apr-1', 'allow_once', undefined);
  });

  it('submits always_allow_workspace when pattern exists and workspace is open', () => {
    const onRespond = vi.fn();
    render(<ToolApprovalCard request={sampleRequest} hasWorkspace={true} onRespond={onRespond} />);

    fireEvent.click(screen.getByRole('button', { name: /Always allow \(git reset \*\)/i }));
    expect(onRespond).toHaveBeenLastCalledWith('apr-1', 'always_allow_workspace', undefined);
  });

  it('includes optional note when denying', () => {
    const onRespond = vi.fn();
    render(<ToolApprovalCard request={sampleRequest} hasWorkspace={false} onRespond={onRespond} />);

    expect(screen.queryByRole('button', { name: /Always allow/i })).toBeNull();
    fireEvent.change(screen.getByLabelText('Approval note'), { target: { value: 'use git status instead' } });
    fireEvent.click(screen.getByRole('button', { name: /Deny/i }));
    expect(onRespond).toHaveBeenLastCalledWith('apr-1', 'deny', 'use git status instead');
  });
});
