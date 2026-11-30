import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import type { Artifact } from '../types/agent';
import { ArtifactPane } from './ArtifactPane';

const artifact: Artifact = {
  id: 'terminal-1',
  title: 'Terminal: test',
  type: 'terminal',
  content: 'first\n',
  timestamp: 1,
};

describe('ArtifactPane', () => {
  it.each(['code', 'diff', 'terminal'] as const)('preserves a user-selected Live Shell draft when a new %s artifact arrives', (type) => {
    const props = { onSelectArtifact: vi.fn(), onClose: vi.fn() };
    const { rerender } = render(<ArtifactPane {...props} artifacts={[artifact]} activeArtifactId={artifact.id} />);
    fireEvent.click(screen.getByRole('button', { name: 'Live Shell' }));
    const input = screen.getByPlaceholderText('Type command and press Enter...') as HTMLInputElement;
    fireEvent.change(input, { target: { value: 'git status --short' } });

    const incoming: Artifact = { ...artifact, id: 'new-artifact', type, title: 'New artifact' };
    rerender(<ArtifactPane {...props} artifacts={[artifact, incoming]} activeArtifactId={incoming.id} />);

    expect(screen.queryByPlaceholderText('Type command and press Enter...')).toBe(input);
    expect(input.value).toBe('git status --short');
    // The new artifact is still available when the user explicitly leaves Shell.
    fireEvent.click(screen.getByRole('button', { name: type === 'code' ? 'Code Viewer' : type === 'diff' ? 'Diff Viewer' : 'Tool Output' }));
    expect(screen.queryByPlaceholderText('Type command and press Enter...')).toBeNull();
    expect(screen.getByRole('combobox', { name: 'Select artifact' })).toBeTruthy();
  });

  it('does not override an explicit shell tab on mount or terminal updates', () => {
    const props = {
      activeArtifactId: artifact.id,
      onSelectArtifact: vi.fn(),
      onClose: vi.fn(),
      initialTab: 'shell' as const,
    };
    const { rerender } = render(<ArtifactPane {...props} artifacts={[artifact]} />);
    expect(screen.getByPlaceholderText('Type command and press Enter...')).toBeTruthy();
    rerender(<ArtifactPane {...props} artifacts={[{ ...artifact, content: 'first\nsecond\n' }]} />);
    expect(screen.getByPlaceholderText('Type command and press Enter...')).toBeTruthy();
  });

  it('toggles between Preview and Raw views for code and markdown artifacts', () => {
    const markdownArtifact: Artifact = {
      id: 'doc-1',
      title: 'Plan doc',
      type: 'markdown',
      content: '# Heading\n- item 1\n- item 2',
      timestamp: 2,
    };
    const props = { onSelectArtifact: vi.fn(), onClose: vi.fn() };
    const { container } = render(<ArtifactPane {...props} artifacts={[markdownArtifact]} activeArtifactId="doc-1" initialTab="code" />);

    const previewBtn = screen.getByRole('button', { name: 'Preview' });
    const rawBtn = screen.getByRole('button', { name: 'Raw' });

    // Default is preview mode, rendering markdown
    expect(previewBtn).toBeTruthy();
    expect(rawBtn).toBeTruthy();
    expect(screen.getByText('Heading')).toBeTruthy();
    expect(previewBtn.className).toContain('text-[#58a6ff]');

    // Click Raw to switch to raw lines view
    fireEvent.click(rawBtn);
    expect(rawBtn.className).toContain('text-[#58a6ff]');
    expect(screen.queryByText('Heading')).toBeNull();
    expect(container.querySelector('.font-mono')).toBeTruthy();

    // Click Preview to switch back
    fireEvent.click(previewBtn);
    expect(screen.getByText('Heading')).toBeTruthy();
    expect(previewBtn.className).toContain('text-[#58a6ff]');
  });

  it('renders sandboxed iframe for HTML artifact preview and raw code for raw mode', () => {
    const htmlArtifact: Artifact = {
      id: 'html-1',
      title: 'Interactive Dashboard',
      type: 'code',
      language: 'html',
      content: '<h1>Live Dashboard</h1><button>Click me</button>',
      timestamp: 3,
    };
    const props = { onSelectArtifact: vi.fn(), onClose: vi.fn() };
    const { container } = render(<ArtifactPane {...props} artifacts={[htmlArtifact]} activeArtifactId="html-1" initialTab="code" />);

    // In preview mode, an iframe is rendered with srcDoc
    const iframe = container.querySelector('iframe');
    expect(iframe).toBeTruthy();
    expect(iframe?.getAttribute('srcDoc')).toContain('Live Dashboard');

    // Switch to raw mode, raw lines are rendered instead of iframe
    fireEvent.click(screen.getByRole('button', { name: 'Raw' }));
    expect(container.querySelector('iframe')).toBeNull();
    expect(container.querySelector('.font-mono')).toBeTruthy();
  });

  it('isolates SVG previews in an empty-sandbox iframe and closes nested code fences safely', () => {
    const svgArtifact: Artifact = {
      id: 'svg-1',
      title: 'Diagram',
      type: 'code',
      language: 'svg',
      content: '<svg><script>window.pwn=1</script><circle r="10"/></svg>',
      timestamp: 4,
    };
    const fencedCodeArtifact: Artifact = {
      id: 'code-1',
      title: 'Snippet',
      type: 'code',
      language: 'ts',
      content: 'const md = "```js\\nalert(1)\\n```";\nconst ok = true;',
      timestamp: 5,
    };
    const props = { onSelectArtifact: vi.fn(), onClose: vi.fn() };
    const { container, rerender } = render(
      <ArtifactPane {...props} artifacts={[svgArtifact, fencedCodeArtifact]} activeArtifactId="svg-1" initialTab="code" />,
    );

    const svgFrame = container.querySelector('iframe');
    expect(svgFrame).toBeTruthy();
    expect(svgFrame?.getAttribute('sandbox')).toBe('');
    expect(svgFrame?.getAttribute('srcDoc')).toContain('<svg>');
    expect(svgFrame?.parentElement?.querySelector('svg')).toBeNull();
    expect(container.querySelector('circle[r="10"]')).toBeNull();

    rerender(
      <ArtifactPane {...props} artifacts={[svgArtifact, fencedCodeArtifact]} activeArtifactId="code-1" initialTab="code" />,
    );
    expect(container.querySelector('pre code')?.textContent).toContain('const ok = true;');
  });

  it('renders data URI image screenshots in preview mode', () => {
    const imgArtifact: Artifact = {
      id: 'img-1',
      title: 'Screenshot: https://example.com',
      type: 'image',
      content: 'data:image/png;base64,iVBORw0KGgo=',
      timestamp: 10,
    };
    render(<ArtifactPane artifacts={[imgArtifact]} activeArtifactId="img-1" initialTab="code" onSelectArtifact={vi.fn()} onClose={vi.fn()} />);
    const img = screen.getByRole('img', { name: 'Screenshot: https://example.com' }) as HTMLImageElement;
    expect(img.src).toContain('data:image/png;base64,iVBORw0KGgo=');
  });

  it('blocks SVG data URIs from rendering as img and summarizes huge base64 PNGs in Raw view', () => {
    const svgDataImg: Artifact = {
      id: 'img-svg',
      title: 'Suspicious SVG data',
      type: 'image',
      content: 'data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=',
      timestamp: 11,
    };
    const bigPng: Artifact = {
      id: 'img-big',
      title: 'Large Screenshot',
      type: 'image',
      content: `data:image/png;base64,${'A'.repeat(4096)}`,
      timestamp: 12,
    };
    const { rerender } = render(
      <ArtifactPane artifacts={[svgDataImg, bigPng]} activeArtifactId="img-svg" initialTab="code" onSelectArtifact={vi.fn()} onClose={vi.fn()} />,
    );
    expect(screen.queryByRole('img')).toBeNull();

    rerender(
      <ArtifactPane artifacts={[svgDataImg, bigPng]} activeArtifactId="img-big" initialTab="code" onSelectArtifact={vi.fn()} onClose={vi.fn()} />,
    );
    expect(screen.getByRole('img', { name: 'Large Screenshot' })).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Raw' }));
    expect(screen.queryByRole('img')).toBeNull();
  });
});
