import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn().mockResolvedValue(() => {}) }));

import { SchedulesModal } from './SchedulesModal';
import type { ScheduledJob } from '../types/agent';

const sampleJob: ScheduledJob = {
  id: 'job-1',
  name: 'Morning audit',
  scheduleKind: 'cron',
  cronExpr: '0 9 * * *',
  prompt: 'Run repo status audit',
  workspaceCwd: 'D:/repo',
  executionMode: 'default',
  enabled: true,
  nextRunAt: Date.now() + 60_000,
  lastStatus: 'completed',
  lastSessionId: 'sess-prev-1',
};

describe('SchedulesModal', () => {
  beforeEach(() => {
    mocks.invoke.mockReset();
    mocks.invoke.mockImplementation(async (cmd: string, args?: any) => {
      if (cmd === 'list_schedules') return [sampleJob];
      if (cmd === 'get_scheduler_paused') return false;
      if (cmd === 'set_scheduler_paused') return Boolean(args?.paused);
      if (cmd === 'run_schedule_now') return 'sess-run-now';
      return null;
    });
  });

  it('loads schedules, pauses scheduler, toggles, creates, runs now, and deletes', async () => {
    const onClose = vi.fn();
    const onOpenSession = vi.fn();
    render(
      <SchedulesModal
        open
        onClose={onClose}
        workspaceCwd="D:/repo"
        onOpenSession={onOpenSession}
      />,
    );

    expect(await screen.findByText('Morning audit')).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: 'Pause scheduler' }));
    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith('set_scheduler_paused', { paused: true }),
    );
    expect(await screen.findByRole('button', { name: 'Resume scheduler' })).toBeTruthy();

    fireEvent.click(screen.getByRole('checkbox', { name: 'Enable Morning audit' }));
    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith('toggle_schedule', { id: 'job-1', enabled: false }),
    );

    fireEvent.change(screen.getByPlaceholderText('Daily security check'), {
      target: { value: 'Nightly test' },
    });
    fireEvent.change(screen.getByPlaceholderText('Instructions the agent will run unattended...'), {
      target: { value: 'Run cargo test' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Create schedule' }));
    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith(
        'create_schedule',
        expect.objectContaining({
          job: expect.objectContaining({
            name: 'Nightly test',
            scheduleKind: 'cron',
            prompt: 'Run cargo test',
          }),
        }),
      ),
    );

    fireEvent.click(screen.getByRole('button', { name: 'Delete Morning audit' }));
    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith('delete_schedule', { id: 'job-1' }),
    );

    fireEvent.click(screen.getByRole('button', { name: 'Run now' }));
    await waitFor(() => expect(onOpenSession).toHaveBeenCalledWith('sess-run-now'));
    expect(onClose).toHaveBeenCalled();
  });

  it('validates required name and prompt before calling create_schedule', async () => {
    render(<SchedulesModal open onClose={vi.fn()} workspaceCwd="D:/repo" />);
    await screen.findByText('Morning audit');

    fireEvent.click(screen.getByRole('button', { name: 'Create schedule' }));
    expect(await screen.findByText('Schedule name and prompt are required.')).toBeTruthy();
    expect(mocks.invoke).not.toHaveBeenCalledWith('create_schedule', expect.anything());
  });

  it('rejects one-shot schedules in the past before calling create_schedule', async () => {
    render(<SchedulesModal open onClose={vi.fn()} workspaceCwd="D:/repo" />);
    await screen.findByText('Morning audit');

    fireEvent.change(screen.getByPlaceholderText('Daily security check'), {
      target: { value: 'Past job' },
    });
    fireEvent.change(screen.getByLabelText('Type'), { target: { value: 'once' } });
    fireEvent.change(screen.getByLabelText('Run at'), { target: { value: '2020-01-01T00:00' } });
    fireEvent.change(screen.getByPlaceholderText('Instructions the agent will run unattended...'), {
      target: { value: 'Run check' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Create schedule' }));

    expect(await screen.findByText('One-shot schedule time must be in the future.')).toBeTruthy();
    expect(mocks.invoke).not.toHaveBeenCalledWith('create_schedule', expect.anything());
  });
});
