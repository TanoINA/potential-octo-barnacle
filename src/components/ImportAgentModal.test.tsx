import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));

import { ImportAgentModal } from './ImportAgentModal';

describe('ImportAgentModal', () => {
  beforeEach(() => {
    mocks.invoke.mockReset();
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'scan_external_agent_configs') {
        return {
          candidates: [
            {
              id: 'rule:hermes:soul-md',
              source: 'hermes',
              kind: 'rule',
              name: 'SOUL.md',
              sourcePath: 'C:/Users/me/.hermes/SOUL.md',
              targetPath: 'C:/Users/me/.aether-agent/rules/hermes-soul.md',
              conflict: false,
              redactedSecretsCount: 0,
              preview: 'Concise assistant rules',
            },
            {
              id: 'mcp:claude:github',
              source: 'claude',
              kind: 'mcp',
              name: 'github',
              sourcePath: 'C:/Users/me/.claude/settings.json',
              targetPath: 'settings.json#mcpServers',
              conflict: true,
              redactedSecretsCount: 2,
              preview: 'MCP (stdio): npx (2 secret env/header entries stripped)',
            },
          ],
          warnings: [],
        };
      }
      if (cmd === 'apply_external_agent_imports') {
        return {
          imported: ['SOUL.md'],
          skipped: [],
          errors: [],
          mcpServersAdded: 0,
        };
      }
      return null;
    });
  });

  it('scans candidates, displays conflict and redaction badges, and invokes apply_external_agent_imports', async () => {
    const onImported = vi.fn();
    render(<ImportAgentModal open workspaceCwd="D:/repo" onClose={vi.fn()} onImported={onImported} />);

    expect(await screen.findByText('SOUL.md')).toBeTruthy();
    expect(screen.getByText('conflict')).toBeTruthy();
    expect(screen.getByText('2 secrets stripped')).toBeTruthy();
    // Non-conflicting SOUL.md preselected; conflicting github unselected initially.
    expect(screen.getByRole('button', { name: 'Import selected (1)' })).toBeTruthy();

    fireEvent.click(screen.getByRole('checkbox', { name: 'Overwrite existing files on conflict' }));
    fireEvent.click(screen.getByRole('button', { name: 'Import selected (1)' }));

    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith('apply_external_agent_imports', {
        workspaceCwd: 'D:/repo',
        selectedIds: ['rule:hermes:soul-md'],
        overwriteConflicts: true,
      }),
    );
    expect(await screen.findByText(/Imported 1 item/)).toBeTruthy();
    expect(onImported).toHaveBeenCalledOnce();
    // Re-scans after apply so conflict badges and checkboxes stay up to date.
    await waitFor(() =>
      expect(
        mocks.invoke.mock.calls.filter(([cmd]) => cmd === 'scan_external_agent_configs').length,
      ).toBeGreaterThanOrEqual(2),
    );
  });
});
