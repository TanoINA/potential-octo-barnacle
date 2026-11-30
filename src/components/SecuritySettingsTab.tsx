import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Shield, ShieldAlert, Plus, Trash2, Save } from 'lucide-react';
import {
  DEFAULT_SECURITY_POLICY,
  type AccessPolicy,
  type ExecutionMode,
  type HooksConfig,
  type ProjectConfig,
  type RuleFileInfo,
  type SecurityPolicyConfig,
  type WorkspaceTrustStatus,
} from '../types/agent';

const HOOK_TEMPLATE = JSON.stringify(
  {
    PreToolUse: [
      { matcher: 'run_command', command: 'echo checking command', timeoutSeconds: 10 },
    ],
    PostToolUse: [],
  },
  null,
  2,
);

function parseLines(text: string): string[] {
  return text.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
}

interface SecuritySettingsTabProps {
  globalPolicy: SecurityPolicyConfig;
  onChangeGlobalPolicy: (next: SecurityPolicyConfig) => void;
  workspaceCwd?: string;
}

type ListFieldKey =
  | 'commandAllowlist'
  | 'commandDenylist'
  | 'domainAllowlist'
  | 'domainDenylist'
  | 'allowedExtraPaths';

function policyToDrafts(policy: SecurityPolicyConfig): Record<ListFieldKey, string> {
  return {
    commandAllowlist: policy.commandAllowlist.join('\n'),
    commandDenylist: policy.commandDenylist.join('\n'),
    domainAllowlist: policy.domainAllowlist.join('\n'),
    domainDenylist: policy.domainDenylist.join('\n'),
    allowedExtraPaths: policy.allowedExtraPaths.join('\n'),
  };
}

export function SecuritySettingsTab({
  globalPolicy,
  onChangeGlobalPolicy,
  workspaceCwd,
}: SecuritySettingsTabProps) {
  const hasWorkspace = Boolean(workspaceCwd && workspaceCwd.trim());
  const [scope, setScope] = useState<'global' | 'project'>('global');
  const [projectConfig, setProjectConfig] = useState<ProjectConfig>({});
  const [projectDirty, setProjectDirty] = useState(false);
  const [trustStatus, setTrustStatus] = useState<WorkspaceTrustStatus | null>(null);
  const [rules, setRules] = useState<RuleFileInfo[]>([]);
  const [hooksDraft, setHooksDraft] = useState('{}');
  const [hooksStatus, setHooksStatus] = useState<string | null>(null);
  const [newRuleName, setNewRuleName] = useState('');
  const [newRuleContent, setNewRuleContent] = useState('');
  const [editingRule, setEditingRule] = useState<RuleFileInfo | null>(null);
  const [statusMessage, setStatusMessage] = useState<string | null>(null);
  const [listDrafts, setListDrafts] = useState<Record<ListFieldKey, string>>(() =>
    policyToDrafts(globalPolicy),
  );

  useEffect(() => {
    if (!hasWorkspace && scope === 'project') {
      setScope('global');
    }
  }, [hasWorkspace, scope]);

  const loadWorkspaceSecurity = async (isActive: () => boolean = () => true) => {
    try {
      const [trust, proj, loadedRules, hooks] = await Promise.all([
        hasWorkspace
          ? invoke<WorkspaceTrustStatus>('get_workspace_trust', { workspaceCwd })
          : Promise.resolve(null),
        hasWorkspace
          ? invoke<ProjectConfig>('get_project_config', { workspaceCwd })
          : Promise.resolve({}),
        invoke<RuleFileInfo[]>('list_rules', { workspaceCwd: hasWorkspace ? workspaceCwd : null }),
        invoke<HooksConfig>('get_hooks_config', { scope, workspaceCwd: hasWorkspace ? workspaceCwd : null }),
      ]);
      if (!isActive()) return;
      const nextProj: ProjectConfig = proj ?? {};
      setTrustStatus(trust);
      setProjectConfig(nextProj);
      setProjectDirty(false);
      setRules(Array.isArray(loadedRules) ? loadedRules : []);
      setHooksDraft(JSON.stringify(hooks ?? { PreToolUse: [], PostToolUse: [] }, null, 2));
      if (scope === 'project') {
        setListDrafts(policyToDrafts({ ...DEFAULT_SECURITY_POLICY, ...(nextProj.security ?? {}) }));
      }
    } catch (err) {
      if (isActive()) setStatusMessage(String(err));
    }
  };

  useEffect(() => {
    let active = true;
    if (scope === 'global') {
      setListDrafts(policyToDrafts(globalPolicy));
    }
    void loadWorkspaceSecurity(() => active);
    return () => {
      active = false;
    };
  }, [workspaceCwd, scope]); // eslint-disable-line react-hooks/exhaustive-deps

  const activePolicy: SecurityPolicyConfig =
    scope === 'project'
      ? { ...DEFAULT_SECURITY_POLICY, ...(projectConfig.security ?? {}) }
      : globalPolicy;

  const updateActivePolicy = (patch: Partial<SecurityPolicyConfig>) => {
    if (scope === 'global') {
      onChangeGlobalPolicy({ ...globalPolicy, ...patch });
      return;
    }
    const nextSecurity: SecurityPolicyConfig = { ...activePolicy, ...patch };
    const nextProject: ProjectConfig = { ...projectConfig, security: nextSecurity };
    setProjectConfig(nextProject);
    setProjectDirty(true);
  };

  const updateListField = (field: ListFieldKey, raw: string) => {
    setListDrafts((prev) => ({ ...prev, [field]: raw }));
    updateActivePolicy({ [field]: parseLines(raw) } as Partial<SecurityPolicyConfig>);
  };

  const handleSaveProjectConfig = async (next: ProjectConfig = projectConfig) => {
    if (!hasWorkspace) return;
    try {
      await invoke('save_project_config', { workspaceCwd, config: next });
      setProjectDirty(false);
      setStatusMessage('Saved .aether-agent/project.json');
      await loadWorkspaceSecurity();
    } catch (err) {
      setStatusMessage(`Error: ${String(err)}`);
    }
  };

  const handleToggleTrust = async (trusted: boolean) => {
    if (!hasWorkspace) return;
    try {
      const updated = await invoke<WorkspaceTrustStatus>('set_workspace_trust', {
        workspaceCwd,
        trusted,
      });
      setTrustStatus(updated);
      setStatusMessage(trusted ? 'Workspace trusted for hooks and project allowlists.' : 'Workspace trust revoked.');
    } catch (err) {
      setStatusMessage(`Error: ${String(err)}`);
    }
  };

  const handleSaveHooks = async () => {
    setHooksStatus(null);
    try {
      const parsed = JSON.parse(hooksDraft) as HooksConfig;
      await invoke('save_hooks_config', {
        scope,
        config: {
          PreToolUse: Array.isArray(parsed.PreToolUse) ? parsed.PreToolUse : [],
          PostToolUse: Array.isArray(parsed.PostToolUse) ? parsed.PostToolUse : [],
        },
        workspaceCwd: hasWorkspace ? workspaceCwd : null,
      });
      setHooksStatus(`Saved ${scope} hooks.json`);
      if (scope === 'project') await loadWorkspaceSecurity();
    } catch (err) {
      setHooksStatus(`Invalid hooks JSON: ${String(err)}`);
    }
  };

  const handleSaveRule = async () => {
    const name = editingRule ? editingRule.name : newRuleName.trim();
    const content = editingRule ? editingRule.content : newRuleContent;
    const ruleScope = editingRule ? editingRule.scope : scope;
    if (!name || !content.trim()) return;
    try {
      await invoke('save_rule', {
        scope: ruleScope,
        name,
        content,
        workspaceCwd: hasWorkspace ? workspaceCwd : null,
      });
      setEditingRule(null);
      setNewRuleName('');
      setNewRuleContent('');
      setStatusMessage(`Saved rule ${name}`);
      await loadWorkspaceSecurity();
    } catch (err) {
      setStatusMessage(`Rule error: ${String(err)}`);
    }
  };

  const handleDeleteRule = async (rule: RuleFileInfo) => {
    try {
      await invoke('delete_rule', {
        scope: rule.scope,
        name: rule.name,
        workspaceCwd: hasWorkspace ? workspaceCwd : null,
      });
      await loadWorkspaceSecurity();
    } catch (err) {
      setStatusMessage(`Rule error: ${String(err)}`);
    }
  };

  return (
    <div className="space-y-5 p-5">
      <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-[#30363d] bg-[#0d1117] p-3">
        <div>
          <h3 className="text-xs font-semibold">Configuration Scope</h3>
          <p className="text-[11px] text-[#8b949e]">
            {scope === 'global'
              ? 'Global defaults apply across all projects.'
              : `Editing ${workspaceCwd}\\.aether-agent\\project.json`}
          </p>
        </div>
        <div className="flex items-center gap-1 rounded-md border border-[#30363d] bg-[#161b22] p-0.5 text-xs">
          <button
            type="button"
            onClick={() => setScope('global')}
            className={`rounded px-2.5 py-1 ${scope === 'global' ? 'bg-[#1f6feb] text-white' : 'text-[#8b949e]'}`}
          >
            Global
          </button>
          <button
            type="button"
            disabled={!hasWorkspace}
            onClick={() => setScope('project')}
            className={`rounded px-2.5 py-1 disabled:opacity-40 ${scope === 'project' ? 'bg-[#1f6feb] text-white' : 'text-[#8b949e]'}`}
            title={hasWorkspace ? 'Configure current workspace overrides' : 'Open a workspace folder first'}
          >
            Current Workspace
          </button>
        </div>
      </div>

      {hasWorkspace && trustStatus && (
        <div
          className={`flex flex-wrap items-center justify-between gap-2 rounded-lg border p-3 text-xs ${
            trustStatus.trusted
              ? 'border-[#238636] bg-[#0d1117]'
              : 'border-[#9e6a03] bg-[#0d1117]'
          }`}
        >
          <div className="flex items-center gap-2 min-w-0">
            {trustStatus.trusted ? (
              <Shield size={15} className="shrink-0 text-[#3fb950]" />
            ) : (
              <ShieldAlert size={15} className="shrink-0 text-[#d29922]" />
            )}
            <div className="min-w-0">
              <div className="font-semibold">
                {trustStatus.trusted ? 'Workspace trusted' : 'Workspace untrusted'}
              </div>
              <div className="text-[11px] text-[#8b949e]">
                Project hooks and allowlist relaxations stay disabled unless this workspace fingerprint is trusted.
              </div>
            </div>
          </div>
          <button
            type="button"
            onClick={() => void handleToggleTrust(!trustStatus.trusted)}
            className="toolbar-button text-xs"
          >
            {trustStatus.trusted ? 'Revoke trust' : 'Trust workspace'}
          </button>
        </div>
      )}

      {scope === 'project' && hasWorkspace && (
        <div className="space-y-3 rounded-lg border border-[#30363d] bg-[#0d1117] p-3">
          <div className="flex items-center justify-between gap-2">
            <label className="settings-label mb-0">Project execution mode override</label>
            <select
              className="settings-input max-w-xs text-xs"
              value={projectConfig.executionMode ?? ''}
              onChange={(e) => {
                setProjectConfig({
                  ...projectConfig,
                  executionMode: (e.target.value || null) as ExecutionMode | null,
                });
                setProjectDirty(true);
              }}
            >
              <option value="">Inherit global setting</option>
              <option value="request_review">Request Review</option>
              <option value="default">Default</option>
              <option value="auto">Auto</option>
              <option value="turbo">Turbo</option>
            </select>
          </div>
          <div className="flex items-center justify-end gap-2">
            {projectDirty && (
              <span className="text-[11px] text-[#d29922]">Unsaved project.json changes</span>
            )}
            <button
              type="button"
              onClick={() => void handleSaveProjectConfig()}
              className="primary-button text-xs"
            >
              <Save size={12} /> Save project.json
            </button>
          </div>
        </div>
      )}

      <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
        <label className="settings-label">
          Command Allowlist (glob or prefix per line)
          <textarea
            className="settings-input min-h-24 resize-y font-mono text-xs"
            value={listDrafts.commandAllowlist}
            onChange={(e) => updateListField('commandAllowlist', e.target.value)}
            placeholder={'git status*\ncargo test*'}
          />
        </label>
        <label className="settings-label">
          Command Denylist (always blocked, even in Turbo)
          <textarea
            className="settings-input min-h-24 resize-y font-mono text-xs"
            value={listDrafts.commandDenylist}
            onChange={(e) => updateListField('commandDenylist', e.target.value)}
            placeholder={'rm -rf *\nformat *'}
          />
        </label>
      </div>

      <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
        <label className="settings-label">
          Internet Access Policy
          <select
            className="settings-input text-xs"
            value={activePolicy.internetPolicy}
            onChange={(e) => updateActivePolicy({ internetPolicy: e.target.value as AccessPolicy })}
          >
            <option value="allow">Allow</option>
            <option value="ask">Ask</option>
            <option value="deny">Deny</option>
          </select>
        </label>
        <label className="settings-label">
          Non-Workspace File Access
          <select
            className="settings-input text-xs"
            value={activePolicy.nonWorkspaceFileAccess}
            onChange={(e) => updateActivePolicy({ nonWorkspaceFileAccess: e.target.value as AccessPolicy })}
          >
            <option value="deny">Deny (Strict)</option>
            <option value="ask">Ask (Extra paths)</option>
            <option value="allow">Allow (Extra paths)</option>
          </select>
        </label>
        <label className="settings-label">
          MCP Tool Policy
          <select
            className="settings-input text-xs"
            value={activePolicy.mcpPolicy}
            onChange={(e) => updateActivePolicy({ mcpPolicy: e.target.value as AccessPolicy })}
          >
            <option value="allow">Allow</option>
            <option value="ask">Ask</option>
            <option value="deny">Deny</option>
          </select>
        </label>
      </div>

      <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
        <label className="settings-label">
          Domain Allowlist
          <textarea
            className="settings-input min-h-20 resize-y font-mono text-xs"
            value={listDrafts.domainAllowlist}
            onChange={(e) => updateListField('domainAllowlist', e.target.value)}
            placeholder="docs.rs"
          />
        </label>
        <label className="settings-label">
          Domain Denylist
          <textarea
            className="settings-input min-h-20 resize-y font-mono text-xs"
            value={listDrafts.domainDenylist}
            onChange={(e) => updateListField('domainDenylist', e.target.value)}
            placeholder="pastebin.com"
          />
        </label>
        <label className="settings-label">
          Allowed Extra Paths
          <textarea
            className="settings-input min-h-20 resize-y font-mono text-xs"
            value={listDrafts.allowedExtraPaths}
            onChange={(e) => updateListField('allowedExtraPaths', e.target.value)}
            placeholder="D:\shared-libs"
          />
        </label>
      </div>

      <section className="space-y-3 rounded-lg border border-[#30363d] bg-[#0d1117] p-3">
        <div className="flex items-center justify-between">
          <div>
            <h3 className="text-xs font-semibold">Rules (`rules/*.md`)</h3>
            <p className="text-[11px] text-[#8b949e]">Markdown rules loaded from `~/.aether-agent/rules` and `.aether-agent/rules`.</p>
          </div>
        </div>
        <div className="max-h-36 space-y-1 overflow-y-auto">
          {rules.length === 0 ? (
            <div className="text-xs text-[#6e7681]">No custom rules defined yet.</div>
          ) : (
            rules.map((r) => (
              <div key={`${r.scope}:${r.name}`} className="flex items-center justify-between gap-2 rounded px-2 py-1 hover:bg-[#161b22] text-xs">
                <button
                  type="button"
                  onClick={() => setEditingRule(r)}
                  className="min-w-0 flex-1 truncate text-left font-mono text-[#58a6ff] hover:underline"
                >
                  [{r.scope}] {r.name}
                </button>
                <button
                  type="button"
                  onClick={() => void handleDeleteRule(r)}
                  className="icon-button text-[#f85149]"
                  aria-label={`Delete rule ${r.name}`}
                >
                  <Trash2 size={12} />
                </button>
              </div>
            ))
          )}
        </div>
        <div className="space-y-2 border-t border-[#30363d] pt-2">
          {!editingRule ? (
            <input
              className="settings-input font-mono text-xs"
              value={newRuleName}
              onChange={(e) => setNewRuleName(e.target.value)}
              placeholder={`New ${scope} rule name (e.g. coding-style)`}
            />
          ) : (
            <div className="flex items-center justify-between text-xs">
              <span className="font-mono text-[#58a6ff]">Editing [{editingRule.scope}] {editingRule.name}</span>
              <button type="button" className="toolbar-button text-[11px]" onClick={() => setEditingRule(null)}>New rule</button>
            </div>
          )}
          <textarea
            className="settings-input min-h-20 resize-y font-mono text-xs"
            value={editingRule ? editingRule.content : newRuleContent}
            onChange={(e) =>
              editingRule
                ? setEditingRule({ ...editingRule, content: e.target.value })
                : setNewRuleContent(e.target.value)
            }
            placeholder="Markdown rule instructions..."
          />
          <button type="button" onClick={() => void handleSaveRule()} className="toolbar-button text-xs">
            <Plus size={12} /> {editingRule ? 'Update rule' : `Create ${scope} rule`}
          </button>
        </div>
      </section>

      <section className="space-y-2 rounded-lg border border-[#30363d] bg-[#0d1117] p-3">
        <div className="flex items-center justify-between gap-2">
          <div>
            <h3 className="text-xs font-semibold">Lifecycle Hooks (`hooks.json` — {scope})</h3>
            <p className="text-[11px] text-[#8b949e]">PreToolUse exit code 2 blocks tool execution; PostToolUse runs after completion.</p>
          </div>
          <div className="flex gap-1.5">
            <button type="button" className="toolbar-button text-xs" onClick={() => setHooksDraft(HOOK_TEMPLATE)}>
              Template
            </button>
            <button type="button" className="toolbar-button text-xs" onClick={() => void handleSaveHooks()}>
              <Save size={12} /> Save hooks
            </button>
          </div>
        </div>
        <textarea
          className="settings-input min-h-28 resize-y font-mono text-xs"
          value={hooksDraft}
          onChange={(e) => setHooksDraft(e.target.value)}
          spellCheck={false}
          aria-label="Hooks JSON configuration"
        />
        {hooksStatus && <p className="text-xs text-[#8b949e]">{hooksStatus}</p>}
      </section>

      {statusMessage && <p className="text-xs text-[#8b949e]">{statusMessage}</p>}
    </div>
  );
}
