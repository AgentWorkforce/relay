import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process';
import { createInterface } from 'node:readline';

import { CoreBridgeError, CoreClosedError, CoreTimeoutError } from './errors.js';
import { ensureObserveBinary, type ObserveBinaryInput } from './install.js';

/** One session, as the core names it. */
export interface SessionTarget {
  /**
   * The provider, e.g. `codex` or `claude-terminal`. More may be added. It
   * does not say which app the session is in: local chats of the Claude
   * desktop app are `claude-terminal` too (see {@link SessionFocus.runtime}).
   */
  kind: string;
  id: string;
}

/** What a session is doing. More states may be added; treat an unknown one as `unknown`. */
export type SessionWorkState =
  | 'working'
  | 'in_progress'
  | 'waiting_for_approval'
  | 'needs_input'
  | 'idle'
  | 'done'
  | 'interrupted'
  | 'failed'
  | 'unknown'
  | (string & {});

/** The core's evidence for {@link SessionWorkState}. */
export interface SessionWorkStatus {
  state: SessionWorkState;
  source: string;
  observed_at_ms: number | null;
  /** The evidence is old: show the state as uncertain. */
  stale: boolean;
  /** A question to its person is open. */
  has_pending_question?: boolean;
  revision: number;
}

/** What holds a session: one a person types in, or a headless process. */
export type SessionHolder = 'interactive' | 'background' | (string & {});

/** The git checkout a session's directory is in. */
export interface SessionGit {
  /** The checkout's top folder. */
  root: string;
  /** Absent when no branch is checked out. */
  branch?: string;
  /** The commit, only when no branch is checked out. */
  commit?: string;
  /** A linked worktree, not the repository's main checkout. */
  worktree: boolean;
}

/**
 * The Relay node of the computer a session runs on. Its id belongs to one
 * workspace and changes when the computer enrolls again.
 */
export interface SessionNode {
  id: string;
  name: string;
}

/** Something outside the session that its agent recorded a link to. */
export interface SessionLink {
  /** More may be added; treat an unknown one as `other`. */
  kind: 'pull_request' | 'other' | (string & {});
  url: string;
  /**
   * What the session did to it: made it, or changed it. Absent when it is
   * linked and no more is known, which does not mean it did nothing.
   */
  role?: 'creator' | 'contributor' | (string & {});
}

/** What started a session: another session, a Relay agent, or both. */
export interface SessionStartedBy {
  session?: SessionTarget;
  /** It may have no session on this computer. */
  agent?: {
    name?: string;
    agent_id?: string;
    /** `false`: only claimed. Do not show it as a fact. */
    verified: boolean;
  };
}

/**
 * A coding-agent session on this computer (`sessions.list`).
 *
 * `git`, `links`, `model`, `created_at_ms` and `started_by` are read in the
 * background: a session can be listed a few seconds before they are. Missing
 * means not known, also on an older core. `directory`, `git` and `links` are
 * private to this computer: ask before you show them to anyone else.
 */
export interface Session {
  target: SessionTarget;
  title: string;
  project: string | null;
  directory: string | null;
  /** It can take a message now. */
  live: boolean;
  /**
   * `false` when no process was found here: it ended, or is known only from a
   * status report. Missing (an older core) means running. Older cores
   * also say `true` for recent Codex threads that no longer run, so use
   * {@link isActive} to choose what to show.
   */
  running?: boolean;
  /** What holds its transcript, for a Claude Code session that runs. */
  holder?: SessionHolder;
  host?: string;
  updated_at_ms: number | null;
  created_at_ms?: number;
  /** Also missing when `directory` is in no checkout. */
  git?: SessionGit;
  /**
   * Whether or not that node started it. Missing when this computer has none in
   * the workspace, from an observer, and for a session that runs elsewhere.
   */
  node?: SessionNode;
  /** Oldest first. Empty: none was found. Missing: this agent's are not read. */
  links?: SessionLink[];
  /** The model of its latest turn, as its provider names it. */
  model?: string;
  /** Missing when a person started it, or it is not known. */
  started_by?: SessionStartedBy;
  /** Absent when nothing is known about what it is doing. */
  work_status?: SessionWorkStatus;
}

/** A kind of {@link SessionSurface}. More may be added; leave out those you do not know. */
export type SessionSurfaceKind =
  /** Its window, which is open now. */
  | 'focus'
  /** The harness's desktop app. */
  | 'app'
  /** A new terminal. */
  | 'terminal'
  /** Its page on the web. */
  | 'web'
  | (string & {});

/** Why a {@link SessionSurface} is not available. Treat an unknown one as `unknown`. */
export type SessionSurfaceReason =
  /** It runs in the cloud. */
  | 'remote'
  /** It runs on another computer, which `detail` names when it is known. */
  | 'other_computer'
  /** The harness is not installed here. */
  | 'not_installed'
  /** The harness keeps nothing that could bring the session back. */
  | 'no_resume'
  /** It was deleted or archived. */
  | 'ended'
  /** Something here has it open now: focus that instead. */
  | 'in_use'
  /** There is not enough evidence to say. */
  | 'unknown'
  | (string & {});

/** The command that resumes a session: run it as it is, without a shell. */
export interface SessionResumeCommand {
  /** The program's absolute path, then its arguments. */
  argv: string[];
  /** The folder to start it in, when it matters. */
  directory: string | null;
  /** Variables to set besides your own environment. */
  env?: Record<string, string>;
}

/** The process whose window a `focus` surface brings to the front. */
export interface SessionFocus {
  /**
   * What runs the session, more exactly than its target's `kind`: a
   * `claude-terminal` session is in a terminal with runtime `claude-terminal`,
   * and in the Claude desktop app with `claude-desktop-local`.
   */
  runtime: string | null;
  pid: number;
  /**
   * When process `pid` started, to recognize a reused `pid`. Microseconds
   * since the Unix epoch on macOS and Windows; clock ticks since boot on Linux
   * (field 22 of `/proc/<pid>/stat`).
   */
  process_start: number;
  /** The terminal's device, e.g. `/dev/ttys004`, when it is in one and it is known. */
  tty: string | null;
}

/** One place where a session can be reached, or why it cannot be reached there. */
export interface SessionSurface {
  kind: SessionSurfaceKind;
  /** What to call it, e.g. `Resume in Codex`. */
  label: string;
  available: boolean;
  /** Why it is not available. */
  reason?: SessionSurfaceReason;
  /** A sentence to show when it is not available. */
  detail?: string;
  /**
   * The link to open, for an available `app` or `web`, and for a `focus` in an
   * app. A `focus` without one is in a terminal: see {@link SessionSurface.focus}.
   */
  url?: string;
  /** For an available `terminal`. */
  command?: SessionResumeCommand;
  /** For an available `focus`. */
  focus?: SessionFocus;
}

/** Where a session can be reached, right now (`sessions.surfaces`). */
export interface SessionSurfaces {
  /** In the order to offer them, those that are not available included. */
  surfaces: SessionSurface[];
  /** Whether it runs on this computer; `null` when that cannot be said here. */
  running: boolean | null;
  /** What holds its transcript, for a Claude Code session that runs. */
  holder?: SessionHolder;
}

/** A part of {@link SessionDetails}. */
export type SessionDetail = 'edits' | 'uncommitted' | 'tasks' | 'usage' | 'permissions';

/** A file that changed. */
export interface FileChange {
  /** Absolute. In {@link SessionDetails.uncommitted}, a new folder ends in its separator. */
  path: string;
  change: 'created' | 'modified' | 'deleted' | 'unknown' | (string & {});
}

/** An item of an agent's own to-do list. */
export interface SessionTask {
  title: string;
  status: 'pending' | 'in_progress' | 'completed' | 'unknown' | (string & {});
}

/** Tokens over the whole session. */
export interface SessionUsage {
  /** Without cache reads. */
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens?: number;
  cache_write_tokens?: number;
  /** Only a cost the agent itself recorded, never an estimate. */
  reported_cost_usd?: number;
}

/**
 * What the agent may do without asking, in its provider's own words, such as
 * `bypassPermissions` or `never`. Show them; do not compare providers.
 */
export interface SessionPermissions {
  approvals?: string;
  sandbox?: string;
}

/**
 * More about a session, read when asked (`sessions.details`). A part you asked
 * for that is missing is not known: never show it as empty.
 */
export interface SessionDetails {
  /**
   * The files this session changed, from its agent's own records. Only a core
   * with a session history has it, which `agent-relay-node` itself is not.
   */
  edits?: {
    files: FileChange[];
    /** `false`: it may have changed files that were not seen. */
    complete: boolean;
  };
  /** Everything uncommitted in the session's checkout, whoever changed it. */
  uncommitted?: FileChange[];
  tasks?: SessionTask[];
  /** As `edits`, only from a core with a session history. */
  usage?: SessionUsage;
  permissions?: SessionPermissions;
}

/**
 * How to bring a session to the front, right now (`sessions.navigation`).
 * @deprecated Use {@link SessionSurfaces}, whose `focus` surface says the same.
 */
export interface SessionNavigation {
  action: 'unavailable' | 'focus_terminal' | 'open_link' | (string & {});
  /** As {@link SessionFocus.runtime}. */
  runtime: string | null;
  pid: number | null;
  /** As {@link SessionFocus.process_start}. */
  process_start: number | null;
  /** With `focus_terminal`, as {@link SessionFocus.tty}. */
  tty: string | null;
  /** With `open_link`, the link to open. */
  url: string | null;
}

/** Why no core is connected. */
export type CoreUnavailableReason =
  | 'not_running'
  | 'unsupported'
  | 'untrusted'
  | 'not_started'
  | 'lost'
  /** There is no usable `agent-relay-node`, and none could be installed. */
  | 'not_installed'
  | (string & {});

/** Where the sessions come from. While not `connected`, the last sessions may be out of date. */
export type CoreState =
  | { state: 'starting' }
  /** Downloading `agent-relay-node`. */
  | { state: 'installing' }
  | { state: 'connected'; source: 'shared' | 'observer' | 'private'; version: string; pid: number }
  | { state: 'unavailable'; reason: CoreUnavailableReason; message?: string };

export interface WatchSessionsOptions {
  /**
   * `auto` (default) reads from the running core when it reports session
   * states, else from a read-only observer that other tools share. `existing`
   * never starts a core. `private` uses an observer of its own.
   */
  core?: 'auto' | 'existing' | 'private';
  /** The core's bridge socket (default: the core's own default). */
  socket?: string;
  /** The `agent-relay-node` to run, instead of an installed one. */
  binary?: string;
  /** Download `agent-relay-node` when none is installed (default true). */
  install?: boolean;
  /** Environment to look in and to run `agent-relay-node` with (default `process.env`). */
  env?: NodeJS.ProcessEnv;
}

/** A live view of this computer's sessions. */
export interface SessionWatcher {
  readonly core: CoreState;
  /** The latest sessions; undefined until the first complete list. */
  readonly sessions: readonly Session[] | undefined;
  /**
   * Calls `listener` with the latest sessions now, if there are any, and on every change.
   * @returns A function that removes the listener
   */
  onSessions(listener: (sessions: readonly Session[]) => void): () => void;
  /**
   * Calls `listener` with the core's state now and on every change.
   * @returns A function that removes the listener
   */
  onCore(listener: (core: CoreState) => void): () => void;
  /**
   * Where a session can be reached, asked afresh: its open window, its desktop
   * app, a terminal command or the web, and why not where it cannot. Ask again
   * when the person chooses, and act on that answer: this only tells, and never
   * opens, focuses or starts anything. Rejects with a `CoreBridgeError`: code
   * `closed` or `unavailable` while no core is connected, `timeout`, or the
   * core's own error kind.
   *
   * A core before `sessions.surfaces` only knows the `focus` surface.
   * @example
   * const { surfaces } = await watcher.surfaces(session.target);
   * const first = surfaces.find((surface) => surface.available);
   */
  surfaces(target: SessionTarget, options?: { timeoutMs?: number }): Promise<SessionSurfaces>;
  /**
   * More about a session than its row has, asked afresh. Ask for what you are
   * about to show: each part costs its own work. What it answers is private to
   * this computer. Rejects as {@link SessionWatcher.surfaces} does; a core
   * before `sessions.details` knows nothing and answers `{}`.
   * @example
   * const { tasks } = await watcher.details(session.target, ['tasks']);
   * if (tasks) render(tasks); // else it is not known
   */
  details(
    target: SessionTarget,
    include: readonly SessionDetail[],
    options?: { timeoutMs?: number }
  ): Promise<SessionDetails>;
  /**
   * How to bring a session to the front, asked afresh. Rejects as
   * {@link SessionWatcher.surfaces} does.
   * @deprecated Use {@link SessionWatcher.surfaces}, whose `focus` surface says the same.
   */
  navigation(target: SessionTarget, options?: { timeoutMs?: number }): Promise<SessionNavigation>;
  close(): void;
  [Symbol.dispose](): void;
}

/**
 * Whether a session is worth showing: it can take a message, or the core knows
 * what it is doing or that it has a question open. {@link Session.running}
 * does not count: it can be true for old history and false for a session
 * known only from a status report.
 * @param session - A session from {@link SessionWatcher.sessions}
 * @returns false for one that is only listed or has only old evidence; true for
 * one that just finished, while the core still has recent evidence of it
 * @example
 * watcher.onSessions((sessions) => render(sessions.filter(isActive)));
 */
export function isActive(session: Session): boolean {
  if (session.live) return true;
  const work = session.work_status;
  return !!work && !work.stale && (work.state !== 'unknown' || work.has_pending_question === true);
}

const RETRY_FIRST_MS = 1_000;
const RETRY_MOST_MS = 60_000;
/** A run this long was healthy, so the next failure starts the retries over. */
const HEALTHY_RUN_MS = 30_000;
const ANSWER_TIMEOUT_MS = 10_000;

/**
 * Watch this computer's coding-agent sessions and what each is doing. Uses
 * the Agent Relay core that is already running, or starts a read-only
 * observer, by running `agent-relay-node observe`; reconnects by itself.
 * Failures are reported as the core's state, never thrown.
 * @param options - Which core to use and where its binary is
 * @returns The watcher; it keeps the process alive until closed
 * @example
 * const watcher = watchSessions();
 * watcher.onSessions((sessions) => render(sessions));
 */
export function watchSessions(options: WatchSessionsOptions = {}): SessionWatcher {
  return new Watcher(options, ensureObserveBinary);
}

interface Pending {
  resolve(value: unknown): void;
  reject(error: Error): void;
}

type FindBinary = (input: ObserveBinaryInput) => Promise<{ binary: string } | { reason: string }>;

/** @internal {@link watchSessions}, with how it finds the binary injected. */
export class Watcher implements SessionWatcher {
  core: CoreState = { state: 'starting' };
  sessions: readonly Session[] | undefined;
  readonly #closing = new AbortController();
  #child: ChildProcessWithoutNullStreams | undefined;
  #retry: NodeJS.Timeout | undefined;
  #delay = RETRY_FIRST_MS;
  #nextId = 1;
  readonly #pending = new Map<number, Pending>();
  readonly #sessionListeners = new Set<(sessions: readonly Session[]) => void>();
  readonly #coreListeners = new Set<(core: CoreState) => void>();
  readonly #options: WatchSessionsOptions;
  readonly #find: FindBinary;

  constructor(options: WatchSessionsOptions, find: FindBinary) {
    this.#options = options;
    this.#find = find;
    void this.#start();
  }

  onSessions(listener: (sessions: readonly Session[]) => void): () => void {
    this.#sessionListeners.add(listener);
    if (this.sessions) notify([listener], this.sessions);
    return () => void this.#sessionListeners.delete(listener);
  }

  onCore(listener: (core: CoreState) => void): () => void {
    this.#coreListeners.add(listener);
    notify([listener], this.core);
    return () => void this.#coreListeners.delete(listener);
  }

  surfaces(target: SessionTarget, options: { timeoutMs?: number } = {}): Promise<SessionSurfaces> {
    return this.#ask('surfaces', target, options) as Promise<SessionSurfaces>;
  }

  details(
    target: SessionTarget,
    include: readonly SessionDetail[],
    options: { timeoutMs?: number } = {}
  ): Promise<SessionDetails> {
    return this.#ask('details', target, options, { include }) as Promise<SessionDetails>;
  }

  navigation(target: SessionTarget, options: { timeoutMs?: number } = {}): Promise<SessionNavigation> {
    return this.#ask('navigation', target, options) as Promise<SessionNavigation>;
  }

  #ask(
    method: 'surfaces' | 'navigation' | 'details',
    target: SessionTarget,
    options: { timeoutMs?: number },
    more: { include?: readonly SessionDetail[] } = {}
  ): Promise<unknown> {
    const child = this.#child;
    if (!child) return Promise.reject(new CoreClosedError('No Agent Relay core is connected.'));
    const id = this.#nextId++;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.#pending.delete(id);
        reject(new CoreTimeoutError(`sessions.${method}`));
      }, options.timeoutMs ?? ANSWER_TIMEOUT_MS);
      const settle =
        <T>(done: (value: T) => void) =>
        (value: T) => {
          clearTimeout(timer);
          this.#pending.delete(id);
          done(value);
        };
      this.#pending.set(id, { resolve: settle(resolve), reject: settle(reject) });
      const { kind, id: session } = target;
      child.stdin.write(`${JSON.stringify({ id, method, target: { kind, id: session }, ...more })}\n`);
    });
  }

  close(): void {
    if (this.#closing.signal.aborted) return;
    this.#closing.abort();
    clearTimeout(this.#retry);
    // `observe` stops when its stdin closes.
    this.#child?.stdin.end();
    this.#child = undefined;
    this.#failPending();
    this.#sessionListeners.clear();
    this.#coreListeners.clear();
  }

  [Symbol.dispose](): void {
    this.close();
  }

  async #start(): Promise<void> {
    const { binary, core = 'auto', env = process.env, install, socket } = this.#options;
    let found: { binary: string } | { reason: string };
    try {
      found = binary
        ? { binary }
        : await this.#find({
            env,
            install,
            signal: this.#closing.signal,
            onDownload: () => this.#setCore({ state: 'installing' }),
          });
    } catch (error) {
      found = { reason: error instanceof Error ? error.message : String(error) };
    }
    if (this.#closing.signal.aborted) return;
    if ('reason' in found) return this.#unavailable('not_installed', found.reason);

    const args = ['observe', '--core', core, ...(socket ? ['--socket', socket] : [])];
    const started = Date.now();
    let child: ChildProcessWithoutNullStreams;
    try {
      child = spawn(found.binary, args, { env, stdio: 'pipe', windowsHide: true });
    } catch (error) {
      // Some failures, such as a path no system accepts, are thrown at once.
      return this.#unavailable('not_started', error instanceof Error ? error.message : String(error));
    }
    this.#child = child;
    let stderr = '';
    let ended = false;
    const end = (message: string) => {
      if (ended) return;
      ended = true;
      if (this.#closing.signal.aborted) return;
      this.#child = undefined;
      this.#failPending();
      if (Date.now() - started >= HEALTHY_RUN_MS) this.#delay = RETRY_FIRST_MS;
      this.#unavailable('not_started', message);
    };
    child.on('error', (error) => end(error.message));
    child.on('close', () => end(stderr.trim() || 'agent-relay-node observe stopped'));
    // A write to a child that just died fails here; `close` reports it.
    child.stdin.on('error', () => {});
    child.stderr.setEncoding('utf8').on('data', (text: string) => {
      stderr = (stderr + text).slice(-500);
    });
    createInterface({ input: child.stdout }).on('line', (line) => {
      if (!this.#closing.signal.aborted && !ended) this.#line(line);
    });
  }

  #line(line: string): void {
    let message: Record<string, unknown>;
    try {
      message = JSON.parse(line) as Record<string, unknown>;
    } catch {
      return;
    }
    if (message.event === 'sessions') {
      this.sessions = message.sessions as Session[];
      notify(this.#sessionListeners, this.sessions);
    } else if (message.event === 'core') {
      const { event: _event, ...core } = message;
      this.#setCore(core as CoreState);
    } else if (typeof message.id === 'number') {
      const pending = this.#pending.get(message.id);
      const error = message.error as { kind: string; message: string } | undefined;
      if (error) pending?.reject(new CoreBridgeError(error.kind, error.message));
      else pending?.resolve(message.result);
    }
  }

  #setCore(core: CoreState): void {
    this.core = core;
    notify(this.#coreListeners, core);
  }

  #unavailable(reason: CoreUnavailableReason, message: string): void {
    this.#retry = setTimeout(() => void this.#start(), this.#delay);
    this.#delay = Math.min(this.#delay * 2, RETRY_MOST_MS);
    this.#setCore({ state: 'unavailable', reason, message });
  }

  #failPending(): void {
    for (const pending of [...this.#pending.values()]) {
      pending.reject(new CoreClosedError('The connection to Agent Relay closed.'));
    }
  }
}

/** A listener that throws does not stop the others, or the watcher. */
function notify<T>(listeners: Iterable<(value: T) => void>, value: T): void {
  for (const listener of [...listeners]) {
    try {
      listener(value);
    } catch {
      // A listener's failure is its own.
    }
  }
}
