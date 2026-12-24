// Pure generator regressions: checked-in artifacts only, no sibling or installed profiles.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import test from 'node:test';
import {
  buildClassificationTable,
  renderMarkdown,
} from '../scripts/generate-profile-compatibility-inventory.mjs';

const artifact = JSON.parse(fs.readFileSync(
  new URL('./fixtures/profile-compatibility-inventory.json', import.meta.url), 'utf8',
));
const doc = fs.readFileSync(
  new URL('../docs/profile-compatibility.md', import.meta.url), 'utf8',
);

function imageParagraph(markdown) {
  const paragraph = markdown.split('\n\n').find((p) =>
    p.startsWith('The current `astramedium` shape includes host image-resize settings.'));
  assert.ok(paragraph, 'image retention paragraph must exist');
  return paragraph;
}

test('entire generated classification table matches the checked-in inventory', () => {
  // The checked-in inventory is a superset of the pure generator table: the
  // degima local-server profile's untyped sampling keys are classified here
  // even though the generator only scans the TS registry sources.
  const expected = buildClassificationTable();
  const artifact = JSON.parse(fs.readFileSync(
    new URL('./fixtures/profile-compatibility-inventory.json', import.meta.url), 'utf8',
  ));
  const byKey = new Map(artifact.classifications.map((row) => [row.key, row]));
  for (const row of expected) {
    const match = byKey.get(row.key);
    assert.ok(match, `generator row missing from inventory: ${row.key}`);
    assert.deepEqual(match, row, `inventory row differs for ${row.key}`);
    byKey.delete(row.key);
  }
  // No inventory row may fall outside the generator table: every new
  // classification the port adds must also be added to the generator.
  assert.deepEqual(
    [...byKey.keys()].sort(),
    [],
    'inventory rows outside the generator table',
  );
});

test('shell notes distinguish Codex policy from supported bounded non-Codex Chat', () => {
  const table = buildClassificationTable();
  for (const key of ['shell-default-timeout-seconds', 'shell-max-timeout-seconds']) {
    const row = table.find((r) => r.key === key);
    assert.equal(row.owner, 'rust-shell-executor');
    assert.match(row.note, /Codex:.*1\.\.4294967295.*-1.*omission 120/);
    assert.match(row.note, /Non-Codex Chat:.*1\.\.7200.*omission 120/);
    assert.match(row.note, /default must not exceed maximum/);
    assert.match(row.note, /-1 rejects/);
    assert.doesNotMatch(row.note, /other APIs reject|inert/);
  }
  assert.match(table.find((r) => r.key === 'shell-default-timeout-seconds').note,
    /per-call override then maximum cap/);
  assert.match(table.find((r) => r.key === 'shell-max-timeout-seconds').note,
    /independent of request\/turn deadlines/);
});

test('pure rendering preserves the intended HostImageResizeSettings paragraph', () => {
  const rendered = renderMarkdown(artifact);
  const paragraph = imageParagraph(rendered);
  assert.equal(paragraph, imageParagraph(doc));
  assert.match(paragraph, /`image-resize\.maxLongEdge`/);
  assert.match(paragraph, /`image-resize\.maxShortEdge`/);
  assert.match(paragraph, /`image-resize\.maxPixels`/);
  assert.match(paragraph, /JSON numbers retained in `HostImageResizeSettings` as external-host data/);
  assert.match(paragraph, /accepts text\/tool prompts and has no image-input\/resizing pipeline/);
  assert.match(paragraph, /not projected into provider requests/);
  assert.match(paragraph, /Non-numeric values reject/);
  assert.equal(renderMarkdown(artifact), rendered, 'rendering is deterministic');
  // Deliberately scoped to F2: unrelated pre-existing friendliglm drift is not repaired here.
});


test('pure renderer preserves the actual Chat and Codex cache contract', () => {
  const cacheParagraph = (markdown) => markdown.split('\n\n').find((p) =>
    p.startsWith('Responses reasoning requires'));
  const paragraph = cacheParagraph(renderMarkdown(artifact));
  assert.ok(paragraph);
  assert.equal(paragraph, cacheParagraph(doc));
  assert.match(paragraph, /OpenAI Chat and Codex also\nuse the session label as a cache routing key unless caching is `off`/);
  assert.match(paragraph, /without using it\nfor response continuation/);
  assert.match(paragraph, /Codex also sends the label as the `session_id` header, and sends\nno retention request/);
  assert.match(paragraph, /stateless prompt caching/);
  assert.doesNotMatch(paragraph, /Codex WebSocket/);
});

test('removed tool spelling is rejected, not classified as a host alias', () => {
  const table = buildClassificationTable();
  const removed = table.find((row) => row.key === 'disabled-tools');
  assert.equal(removed.classification, 'rejected');
  assert.match(removed.note, /unknown ephemeral key/);
  const current = table.find((row) => row.key === 'tools.disabled');
  assert.match(current.note, /Codex bounded string array; registered Rust tools reject/);
  const paragraph = (markdown) => markdown.split('## Disabled tool settings (issue 253)\n\n')[1]
    ?.split('\n\n## ')[0];
  assert.ok(paragraph(doc));
  assert.equal(paragraph(renderMarkdown(artifact)), paragraph(doc));
  assert.match(paragraph(doc), /not parsed or translated/);
  assert.match(paragraph(doc), /unknown `ephemeralSettings` key as inert/);
});


test('Fireworks and LM Studio are supported Chat providers in generated classifications', () => {
  const rows = artifact.profiles.synthetic.filter((row) =>
    ['supported.fireworks.synthetic.json', 'supported.lm-studio.synthetic.json'].includes(row.file));
  assert.deepEqual(rows.map((row) => row.kind), [
    'supported-chat-provider-shape',
    'supported-chat-provider-shape',
  ]);
  assert.ok(rows.every((row) => row.expectedOutcome.includes('Chat Completions target resolves offline')));
});
