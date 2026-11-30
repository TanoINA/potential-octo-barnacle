import { fireEvent, render, screen } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));

import { useState } from 'react';
import { SecuritySettingsTab } from './SecuritySettingsTab';
import { DEFAULT_SECURITY_POLICY, type SecurityPolicyConfig } from '../types/agent';

function Harness({ onChange }: { onChange: (next: SecurityPolicyConfig) => void }) {
  const [policy, setPolicy] = useState<SecurityPolicyConfig>(DEFAULT_SECURITY_POLICY);
  return (
    <SecuritySettingsTab
      globalPolicy={policy}
      onChangeGlobalPolicy={(next) => {
        setPolicy(next);
        onChange(next);
      }}
    />
  );
}

describe('SecuritySettingsTab', () => {
  beforeEach(() => {
    mocks.invoke.mockReset();
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'list_rules') return [];
      if (cmd === 'get_hooks_config') return { PreToolUse: [], PostToolUse: [] };
      return null;
    });
  });

  it('preserves trailing spaces and newlines while typing allowlist/denylist patterns', async () => {
    const onChange = vi.fn();
    render(<Harness onChange={onChange} />);

    const allowBox = (await screen.findByPlaceholderText(/git status\*/)) as HTMLTextAreaElement;
    fireEvent.change(allowBox, { target: { value: 'git ' } });
    expect(allowBox.value).toBe('git ');

    fireEvent.change(allowBox, { target: { value: 'git status*\n' } });
    expect(allowBox.value).toBe('git status*\n');

    fireEvent.change(allowBox, { target: { value: 'git status*\ncargo test*' } });
    expect(allowBox.value).toBe('git status*\ncargo test*');
    expect(onChange).toHaveBeenLastCalledWith(
      expect.objectContaining({
        commandAllowlist: ['git status*', 'cargo test*'],
      }),
    );
  });
});
