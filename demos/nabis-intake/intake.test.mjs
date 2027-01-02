import assert from 'node:assert/strict';
import { test } from 'node:test';
import { draftCrm, fixture, research, reviewCrm, routeSlackEvent, routeSlackRecord } from './intake.mjs';

test('the replay routes only the exact top-level test message', async () => {
  const envelope = await fixture('slack-event');
  assert.equal(routeSlackEvent(envelope, 'CDEMOONLY', 'fixture_replay').caseId, 'juniper-001');
  for (const change of [
    { channel: 'CNOTAPPROVED' },
    { subtype: 'message_changed' },
    { thread_ts: envelope.event.ts },
    { bot_id: 'BDEMO' },
    { text: envelope.event.text + ' please' },
  ]) {
    assert.throws(() =>
      routeSlackEvent({ ...envelope, event: { ...envelope.event, ...change } }, 'CDEMOONLY', 'fixture_replay')
    );
  }
});

test('the Relayfile adapter requires the approved path, channel and matching unedited human message', () => {
  const channel = 'CEXAMPLE01';
  const ts = '1796191200.000100';
  const pathTs = ts.replace('.', '_');
  const path = `/slack/channels/${channel}__approved-test/messages/${pathTs}/meta.json`;
  const record = {
    channel,
    ts,
    text: '[UC2 SYNTHETIC] intake juniper-001',
    user_is_bot: false,
    edited_ts: null,
    thread_ts: null,
    has_files: false,
  };
  assert.deepEqual(routeSlackRecord(record, channel, path), {
    caseId: 'juniper-001',
    source: 'relayfile_slack_record',
    channelId: channel,
    messageTs: ts,
  });
  assert.throws(() => routeSlackRecord(record, 'COTHER123', path));
  assert.throws(() => routeSlackRecord(record, channel, path.replace('/messages/', '/threads/')));
  assert.throws(() => routeSlackRecord(record, channel, path.replace(pathTs, '1796191200_000101')));
  for (const change of [
    { channel: 'COTHER123' },
    { edited_ts: ts },
    { thread_ts: ts },
    { user_is_bot: true },
    { bot_id: 'BDEMO' },
    { subtype: 'message_changed' },
    { has_files: true },
    { text: 'ordinary Slack content' },
  ]) {
    assert.throws(() => routeSlackRecord({ ...record, ...change }, channel, path));
  }
});

test('the Relayfile adapter routes a live-created webhook record with matching Slack metadata', () => {
  const channel = 'CEXAMPLE01';
  const ts = '1796191200.000100';
  const text = '[UC2 SYNTHETIC] intake juniper-001';
  const user = 'UEXAMPLE01';
  const path = `/slack/channels/${channel}__approved-test/messages/1796191200_000100/meta.json`;
  const rawEvent = { type: 'message', channel, ts, text, user };
  const record = {
    channel,
    ts,
    text,
    user,
    is_bot: false,
    bot_id: '',
    edited_ts: null,
    thread_ts: null,
    _webhook: { eventType: 'message.created' },
    raw_event: rawEvent,
  };
  assert.deepEqual(routeSlackRecord(record, channel, path), {
    caseId: 'juniper-001',
    source: 'relayfile_slack_record',
    channelId: channel,
    messageTs: ts,
  });
  for (const rawChange of [
    { ts: '1796191200.000101' },
    { user: 'UOTHER123' },
    { edited: { ts } },
    { thread_ts: ts },
    { files: [{ id: 'FEXAMPLE01' }] },
    { bot_id: 'BEXAMPLE01' },
    { app_id: 'AEXAMPLE01' },
    { subtype: 'bot_message' },
  ]) {
    assert.throws(() =>
      routeSlackRecord({ ...record, raw_event: { ...rawEvent, ...rawChange } }, channel, path)
    );
  }
  assert.throws(() => routeSlackRecord({ ...record, is_bot: true }, channel, path));
  assert.throws(() => routeSlackRecord({ ...record, has_files: true }, channel, path));
  assert.throws(() =>
    routeSlackRecord({ ...record, _webhook: { eventType: 'message.updated' } }, channel, path)
  );
});

test('review excludes an uncorroborated phone and recomputes CRM dedupe from the fixture', async () => {
  const [{ sources }, { contacts }] = await Promise.all([fixture('sources'), fixture('crm')]);
  const packet = research(sources);
  assert.ok(packet.phone.value, 'the reviewer should receive the proposed phone');
  const draft = draftCrm(packet, contacts);
  const review = reviewCrm(draft, sources, contacts);
  assert.equal(review.dedupe.existingRecordId, 'mock-crm-042');
  assert.equal(review.dedupeVerified, true);
  assert.equal(review.status, 'draft_only');
  assert.equal(review.findings.phone.status, 'unverifiable');
  assert.equal(Object.hasOwn(review.fields, 'phone'), false);
  assert.equal(review.crmWrites, 0);
  const tamperedDraft = { ...draft, existingRecordId: 'mock-crm-043' };
  assert.equal(reviewCrm(tamperedDraft, sources, contacts).status, 'hold');
  const forgedClaim = {
    ...draft,
    fields: { ...draft.fields, email: { ...packet.email, value: 'wrong.example' } },
  };
  assert.equal(reviewCrm(forgedClaim, sources, contacts).status, 'hold');
});

test('zero CRM matches creates a proposed record and multiple matches require human dedupe', async () => {
  const { sources } = await fixture('sources');
  const packet = research(sources);
  assert.equal(draftCrm(packet, []).action, 'create_draft');
  const ambiguous = [
    { id: 'mock-1', email: '  Arden@Juniper-Demo.Example  ' },
    { id: 'mock-2', email: 'arden@juniper-demo.example' },
  ];
  const draft = draftCrm(packet, ambiguous);
  assert.equal(draft.matchCount, 2);
  assert.equal(draft.action, 'hold_for_dedupe');
  assert.equal(draft.existingRecordId, null);
  assert.equal(reviewCrm(draft, sources, ambiguous).status, 'hold');
});

test('a blank field from a trusted source leaves a corroborated value intact', async () => {
  const { sources } = await fixture('sources');
  const blank = { id: 'fictional-blank-roster', kind: 'opt_in_roster', fields: { email: '' } };
  const sourceSet = [blank, ...sources];
  const packet = research(sourceSet);
  assert.equal(packet.email.value, 'arden@juniper-demo.example');

  const review = reviewCrm(draftCrm(packet, []), sourceSet, []);
  assert.equal(review.fields.email, packet.email.value);
  assert.equal(review.findings.email.status, 'verified');
  assert.deepEqual(review.findings.email.citations, packet.email.citations);
});
