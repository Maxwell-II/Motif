import { beforeEach, expect, test, vi } from 'vitest';

const invoke = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
import * as repo from './repo';

beforeEach(() => invoke.mockReset());

test('loads and relocates a legacy word as a normal item', async () => {
  const content = '---\nid: old\nkind: word\nstatus: inbox\ncreated_at: 2024-01-01T00:00:00Z\nupdated_at: 2024-01-01T00:00:00Z\n---\nlegacy text';
  invoke.mockImplementation(async (command, args) => {
    if (command === 'get_data_dir') return '/data';
    if (command === 'list_records') return args.sub === 'items/words' ? [{ name: 'old.md', content }] : [];
  });
  await repo.reload();
  expect(await repo.listItems()).toEqual([expect.objectContaining({ id: 'old', content: 'legacy text', status: 'inbox' })]);
  expect(await repo.countInbox()).toBe(1);
  expect(invoke).toHaveBeenCalledWith('move_record', { dir: '/data', fromSub: 'items/words', toSub: 'items', name: 'old.md' });
  await repo.updateItemContent('old', 'updated');
  const write = invoke.mock.calls.find(([command]) => command === 'write_record_atomic');
  expect(write?.[1].content).not.toContain('kind:');
});
