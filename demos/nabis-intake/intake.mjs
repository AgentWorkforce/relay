import { isDeepStrictEqual } from 'node:util';
import { readFile } from 'node:fs/promises';

export const caseId = 'juniper-001';
export const channel = 'uc2-local-review';
const command = `[UC2 SYNTHETIC] intake ${caseId}`;
const fields = ['name', 'company', 'email', 'role', 'phone'];
const trustedKinds = new Set(['staff_directory', 'opt_in_roster']);

export async function fixture(name) {
  return JSON.parse(await readFile(new URL(`./fixtures/${name}.json`, import.meta.url), 'utf8'));
}

export function routeSlackEvent(envelope, allowedChannel, source) {
  const event = envelope?.event;
  if (
    envelope?.type !== 'event_callback' ||
    event?.type !== 'message' ||
    event.channel !== allowedChannel ||
    !isChannelId(event.channel) ||
    event.subtype !== undefined ||
    event.bot_id !== undefined ||
    event.thread_ts !== undefined ||
    event.text !== command ||
    typeof event.ts !== 'string' ||
    !/^\d{10}\.\d{6}$/.test(event.ts)
  ) {
    throw new Error('Slack event does not match the approved channel and exact UC2 fixture trigger');
  }

  return { caseId, source, channelId: event.channel, messageTs: event.ts };
}

function isChannelId(value) {
  return typeof value === 'string' && /^[CG][A-Z0-9]{7,}$/.test(value);
}

export function slackRecordTimestamp(path, approvedChannel) {
  const match = /^\/slack\/channels\/([^/]+)\/messages\/(\d{10}[._]\d{6})(?:\/meta)?\.json$/.exec(path);
  const channelId = match?.[1].split('__')[0];
  if (!isChannelId(approvedChannel) || channelId !== approvedChannel || approvedChannel === 'CDEMOONLY') {
    throw new Error('Expected a top-level Slack message record path in the approved test channel');
  }
  return match[2].replace('_', '.');
}

export function routeSlackRecord(record, approvedChannel, path) {
  const ts = slackRecordTimestamp(path, approvedChannel);
  const message =
    record?._webhook !== undefined || record?.raw_event !== undefined
      ? normalizeSlackWebhookRecord(record)
      : record;
  if (
    message?.channel !== approvedChannel ||
    message.ts !== ts ||
    message.user_is_bot !== false ||
    message.subtype !== undefined ||
    message.bot_id !== undefined ||
    message.edited_ts !== null ||
    message.thread_ts !== null ||
    message.has_files !== false
  ) {
    throw new Error('Expected a new human-authored Slack message in the approved test channel');
  }
  return routeSlackEvent(
    { type: 'event_callback', event: { type: 'message', channel: message.channel, ts, text: message.text } },
    approvedChannel,
    'relayfile_slack_record'
  );
}

function normalizeSlackWebhookRecord(record) {
  const event = record.raw_event;
  if (
    record._webhook?.eventType !== 'message.created' ||
    event?.type !== 'message' ||
    event.channel !== record.channel ||
    event.ts !== record.ts ||
    event.text !== record.text ||
    event.user !== record.user ||
    typeof event.user !== 'string' ||
    !/^[UW][A-Z0-9]{7,}$/.test(event.user) ||
    event.app_id != null ||
    event.edited != null ||
    event.thread_ts != null ||
    record.has_files === true ||
    (event.files !== undefined && (!Array.isArray(event.files) || event.files.length > 0))
  ) {
    return undefined;
  }

  return {
    channel: record.channel,
    ts: record.ts,
    text: record.text,
    user_is_bot: record.is_bot,
    subtype: event.subtype ?? record.subtype,
    bot_id: event.bot_id ?? (record.bot_id || undefined),
    edited_ts: record.edited_ts,
    thread_ts: record.thread_ts,
    has_files: false,
  };
}

export function research(sources) {
  return Object.fromEntries(
    fields.map((field) => {
      const evidence = sources.filter((source) => source.fields[field]);
      if (!evidence.length) return [field, null];
      return [field, { value: evidence[0].fields[field], citations: evidence.map((source) => source.id) }];
    })
  );
}

function canonicalEmail(value) {
  return value?.trim().toLowerCase();
}

export function draftCrm(researchPacket, contacts) {
  const email = canonicalEmail(researchPacket.email?.value);
  const matches = email ? contacts.filter((contact) => canonicalEmail(contact.email) === email) : [];
  let action = 'hold_for_dedupe';
  if (email && matches.length === 0) action = 'create_draft';
  if (matches.length === 1) action = 'update_existing_draft';
  return {
    action,
    existingRecordId: matches.length === 1 ? matches[0].id : null,
    matchCount: matches.length,
    fields: { ...researchPacket },
  };
}

export function reviewCrm(draft, sources, contacts) {
  const findings = {};
  const verified = {};
  for (const field of fields) {
    const claim = draft.fields[field];
    const trustedSources = sources.filter(
      (source) => trustedKinds.has(source.kind) && Boolean(source.fields[field])
    );
    const corroborated =
      claim &&
      trustedSources.length > 0 &&
      trustedSources.every((source) => source.fields[field] === claim.value) &&
      trustedSources.some((source) => claim.citations.includes(source.id));
    if (corroborated) {
      verified[field] = claim.value;
      findings[field] = { status: 'verified', citations: trustedSources.map((source) => source.id) };
    } else {
      findings[field] = {
        status: 'unverifiable',
        reason: trustedSources.length
          ? 'The candidate value or citations disagree with the source fixtures.'
          : 'No attributable source fixture supports this field.',
      };
    }
  }

  // Recompute matches from the verified address and a fresh read of the CRM fixture.
  const expected = draftCrm({ email: { value: verified.email } }, contacts);
  const dedupe = {
    action: draft.action,
    existingRecordId: draft.existingRecordId,
    matchCount: draft.matchCount,
  };
  const { fields: _fields, ...expectedDedupe } = expected;
  const dedupeVerified = isDeepStrictEqual(dedupe, expectedDedupe);
  const status =
    dedupeVerified && verified.email && draft.action !== 'hold_for_dedupe' ? 'draft_only' : 'hold';
  return { status, dedupeVerified, dedupe, fields: verified, findings, crmWrites: 0 };
}
