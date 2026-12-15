/**
 * Workflow path parsing: extract the `paths` declarations from a workflow file
 * (YAML or TypeScript) without executing it, plus file-type inference helpers.
 *
 * These are pure, side-effect-free parsers split out of `workflows.ts` so the
 * cloud execution code stays focused on auth/S3/API orchestration while the
 * text parsing stays small and independently testable. The TypeScript parser is
 * deliberately a lightweight literal scanner (not a full TS parse) — it only
 * needs to recover statically-declared `paths: [{ name, path, ... }]` entries.
 */
import path from 'node:path';

import type { WorkflowFileType } from './types.js';

export type WorkflowPathDefinition = {
  name: string;
  path: string;
  pushBranch?: string;
  pushBase?: string;
  pushPrBody?: string;
};

// YAML single quotes escape an apostrophe by doubling it. Backslashes can
// escape both kinds of quote in TypeScript, but only " in double-quoted YAML.
function readQuotedValue(value: string, syntax: 'yaml' | 'ts', start = 0): string | null {
  const quote = value[start];
  const doubled = syntax === 'yaml' && quote === "'";
  let result = '';
  for (let i = start + 1; i < value.length; i++) {
    const ch = value[i];
    const next = value[i + 1];
    const escapedQuote = next === '"' || (syntax === 'ts' && next === "'");
    if (doubled && ch === "'" && next === "'") {
      result += "'";
      i++;
    } else if (!doubled && ch === '\\' && (escapedQuote || next === '\\')) {
      result += next;
      i++;
    } else if (ch === quote) {
      return result;
    } else {
      result += ch;
    }
  }
  return null;
}

function stripYamlScalar(raw: string): string {
  const value = raw.trim();
  // Quoted scalars: locate the matching closing quote and strip a trailing
  // comment only after the close. Avoids corrupting values like
  // `"Fix issue #123"` where `#` is part of the string, not a YAML comment.
  if (value.startsWith('"') || value.startsWith("'")) {
    const decoded = readQuotedValue(value, 'yaml');
    if (decoded !== null) return decoded;
    // Unterminated quote — fall through and treat as a plain scalar.
  }
  // Unquoted scalar: a `#` preceded by whitespace starts a YAML comment.
  const commentIndex = value.search(/\s#/);
  if (commentIndex !== -1) {
    return value.slice(0, commentIndex).trim();
  }
  return value;
}

const FIELD_KEY_RE = /^[A-Za-z_][A-Za-z0-9_-]*$/;

function setPathField(target: Partial<WorkflowPathDefinition>, key: string, value: string): void {
  switch (key) {
    case 'name':
      target.name = value;
      break;
    case 'path':
      target.path = value;
      break;
    case 'pushBranch':
      target.pushBranch = value;
      break;
    case 'pushBase':
      target.pushBase = value;
      break;
    case 'pushPrBody':
      target.pushPrBody = value;
      break;
  }
}

function assignPathField(target: Partial<WorkflowPathDefinition>, text: string): void {
  // Manual split avoids polynomial backtracking on inputs like "A:\t\t\t...".
  const colonIndex = text.indexOf(':');
  if (colonIndex === -1) return;
  const key = text.slice(0, colonIndex).trimEnd();
  if (!FIELD_KEY_RE.test(key)) return;
  setPathField(target, key, stripYamlScalar(text.slice(colonIndex + 1)));
}

const BLOCK_SCALAR_HEADER_RE = /^([|>])([+-]?)\d*\s*(#.*)?$/;

/**
 * Collect a YAML block scalar's body. Starting at `startIndex`, consume every
 * line indented deeper than `keyIndent` (blank lines included), dedent by the
 * block's own indentation, then join: literal (`|`) preserves newlines, folded
 * (`>`) joins each paragraph's lines with spaces and separates paragraphs with
 * a newline. Returns the joined content and the index of the last consumed line.
 */
function collectBlockScalar(
  lines: string[],
  startIndex: number,
  keyIndent: number,
  style: '|' | '>'
): { content: string; endIndex: number } {
  const body: string[] = [];
  let blockIndent = -1;
  let i = startIndex;
  for (; i < lines.length; i += 1) {
    const line = lines[i];
    if (line.trim() === '') {
      body.push('');
      continue;
    }
    const indent = line.match(/^\s*/)?.[0].length ?? 0;
    if (indent <= keyIndent) break;
    if (blockIndent === -1) blockIndent = indent;
    body.push(line.slice(blockIndent));
  }
  // `i` now points at the first line outside the block (or past the end).
  while (body.length && body[body.length - 1] === '') body.pop();

  let content: string;
  if (style === '|') {
    content = body.join('\n');
  } else {
    const paragraphs: string[] = [];
    let buffer: string[] = [];
    for (const line of body) {
      if (line === '') {
        if (buffer.length) {
          paragraphs.push(buffer.join(' '));
          buffer = [];
        }
      } else {
        buffer.push(line);
      }
    }
    if (buffer.length) paragraphs.push(buffer.join(' '));
    content = paragraphs.join('\n');
  }
  return { content, endIndex: i - 1 };
}

/**
 * Assign one `key: value` field. If the value is a YAML block scalar header
 * (`|` or `>`, with optional chomping/comment), gather the following indented
 * lines as the field's content and return the index of the last consumed line;
 * otherwise assign the inline scalar and return `startIndex` unchanged.
 */
function assignPathFieldWithBlock(
  target: Partial<WorkflowPathDefinition>,
  text: string,
  keyIndent: number,
  lines: string[],
  startIndex: number
): number {
  const colonIndex = text.indexOf(':');
  if (colonIndex === -1) return startIndex;
  const key = text.slice(0, colonIndex).trimEnd();
  if (!FIELD_KEY_RE.test(key)) return startIndex;

  const rawValue = text.slice(colonIndex + 1).trim();
  const blockMatch = BLOCK_SCALAR_HEADER_RE.exec(rawValue);
  if (blockMatch) {
    const { content, endIndex } = collectBlockScalar(
      lines,
      startIndex + 1,
      keyIndent,
      blockMatch[1] as '|' | '>'
    );
    setPathField(target, key, content);
    return endIndex;
  }

  setPathField(target, key, stripYamlScalar(text.slice(colonIndex + 1)));
  return startIndex;
}

function parseYamlWorkflowPaths(content: string): WorkflowPathDefinition[] {
  const paths: WorkflowPathDefinition[] = [];
  const lines = content.split(/\r?\n/);
  let inPaths = false;
  let baseIndent = 0;
  let current: Partial<WorkflowPathDefinition> | null = null;

  const flush = () => {
    if (current?.name && current.path) {
      paths.push({
        name: current.name,
        path: current.path,
        ...(current.pushBranch ? { pushBranch: current.pushBranch } : {}),
        ...(current.pushBase ? { pushBase: current.pushBase } : {}),
        ...(current.pushPrBody ? { pushPrBody: current.pushPrBody } : {}),
      });
    }
    current = null;
  };

  for (let i = 0; i < lines.length; i += 1) {
    const rawLine = lines[i];
    if (!rawLine.trim() || rawLine.trimStart().startsWith('#')) continue;
    const indent = rawLine.match(/^\s*/)?.[0].length ?? 0;
    const trimmed = rawLine.trim();

    if (!inPaths) {
      if (/^paths\s*:/.test(trimmed)) {
        inPaths = true;
        baseIndent = indent;
      }
      continue;
    }

    if (indent <= baseIndent && !trimmed.startsWith('-')) {
      break;
    }

    if (trimmed.startsWith('-')) {
      flush();
      current = {};
      const rest = trimmed.slice(1).trim();
      if (rest) assignPathField(current, rest);
      continue;
    }

    if (current) {
      // Property lines may carry a YAML block scalar (`pushPrBody: |`), whose
      // body spans the following more-indented lines; advance past them.
      i = assignPathFieldWithBlock(current, trimmed, indent, lines, i);
    }
  }
  flush();

  return paths;
}

function isTsQuote(ch: string): boolean {
  return ch === '"' || ch === "'" || ch === '`';
}

function findTsLiteralEnd(source: string, start: number): number {
  const quote = source[start];
  for (let i = start + 1; i < source.length; i++) {
    const ch = source[i];
    if (ch === quote) return i;
    if (ch === '\\') {
      i += source[i + 1] === '\r' && source[i + 2] === '\n' ? 2 : 1;
    } else if (quote !== '`' && (ch === '\n' || ch === '\r')) {
      // A stray quote (e.g. in a regex) cannot open a multiline string.
      return i;
    }
  }
  return source.length;
}

/**
 * Hide comments and literal contents from structural searches. Keep the quote
 * delimiters and offsets so we can read each value from the original source.
 * A PR description can itself contain examples of `path:` or `.paths([...])`.
 */
function maskTsSource(source: string): string {
  let out = '';
  let i = 0;
  while (i < source.length) {
    const ch = source[i];
    const start = i;
    if (isTsQuote(ch)) {
      i = findTsLiteralEnd(source, start);
      out += ch + ' '.repeat(i - start - 1);
      if (i < source.length) out += source[i++];
    } else if (ch === '/' && source[i + 1] === '/') {
      i += 2;
      while (i < source.length && source[i] !== '\n') i++;
      out += ' '.repeat(i - start);
    } else if (ch === '/' && source[i + 1] === '*') {
      const close = source.indexOf('*/', i + 2);
      i = close === -1 ? source.length : close + 2;
      out += ' '.repeat(i - start);
    } else {
      out += ch;
      i++;
    }
  }
  return out;
}

function findMatchingBracket(
  mask: string,
  start: number,
  open: string,
  close: string,
  limit = mask.length
): number {
  let depth = 0;
  for (let i = start; i < limit; i++) {
    if (mask[i] === open) depth++;
    else if (mask[i] === close && --depth === 0) return i;
  }
  return -1;
}

function* extractPathObjects(mask: string): Generator<{ start: number; end: number }> {
  for (const pattern of [/\bpaths\s*:\s*/g, /\.paths\s*\(\s*/g]) {
    while (pattern.exec(mask)) {
      // A quoted value cannot declare a path array. Don't take a later array instead.
      if (isTsQuote(mask[pattern.lastIndex])) continue;
      const arrayStart = mask.indexOf('[', pattern.lastIndex);
      if (arrayStart === -1) break;
      const arrayEnd = findMatchingBracket(mask, arrayStart, '[', ']');
      if (arrayEnd === -1) break;
      pattern.lastIndex = arrayEnd + 1;

      for (let start = arrayStart + 1; start < arrayEnd; start++) {
        if (mask[start] !== '{') continue;
        const end = findMatchingBracket(mask, start, '{', '}', arrayEnd);
        if (end === -1) break;
        yield { start, end };
        start = end;
      }
    }
  }
}

function parseTypeScriptWorkflowPaths(content: string): WorkflowPathDefinition[] {
  const paths: WorkflowPathDefinition[] = [];
  const mask = maskTsSource(content);
  for (const { start, end } of extractPathObjects(mask)) {
    const object = mask.slice(start, end + 1);
    const fields: Partial<WorkflowPathDefinition> = {};
    const properties = /\b(name|path|pushBranch|pushBase|pushPrBody)\s*:\s*['"]/g;
    for (const match of object.matchAll(properties)) {
      const key = match[1] as keyof WorkflowPathDefinition;
      if (fields[key] !== undefined) continue;
      const quote = start + match.index + match[0].length - 1;
      const value = readQuotedValue(content, 'ts', quote);
      if (value !== null) fields[key] = value;
    }

    const { name, path, pushBranch, pushBase, pushPrBody } = fields;
    if (name && path) {
      paths.push({
        name,
        path,
        ...(pushBranch ? { pushBranch } : {}),
        ...(pushBase ? { pushBase } : {}),
        ...(pushPrBody ? { pushPrBody } : {}),
      });
    }
  }
  return paths;
}

export function parseWorkflowPaths(content: string, fileType: WorkflowFileType): WorkflowPathDefinition[] {
  if (fileType === 'yaml') {
    return parseYamlWorkflowPaths(content);
  }
  return parseTypeScriptWorkflowPaths(content);
}

export function inferWorkflowFileType(filePath: string): WorkflowFileType | null {
  const ext = path.extname(filePath).toLowerCase();
  switch (ext) {
    case '.yaml':
    case '.yml':
      return 'yaml';
    case '.ts':
    case '.mts':
    case '.cts':
      return 'ts';
    default:
      return null;
  }
}

export function shouldSyncCodeByDefault(_workflowArg: string, _explicitFileType?: WorkflowFileType): boolean {
  return true;
}
