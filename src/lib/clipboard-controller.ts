import type { ClipboardPayload, HostProfile } from '../types';

export type ClipboardState = { kind: 'idle' | 'busy' | 'accepted' | 'copied' | 'error'; message: string };
type Dependencies = {
  direction: HostProfile['clipboardDirection'];
  read(): Promise<ClipboardPayload>;
  write(text: ClipboardPayload): Promise<void>;
  publish(text: ClipboardPayload): Promise<void>;
  request(): Promise<void>;
  paste(): Promise<void>;
  allowIncoming?(): boolean;
  state(state: ClipboardState): void;
};
export const sendsClipboard = (direction: HostProfile['clipboardDirection']) => direction === 'bidirectional' || direction === 'localToRemote';
export const receivesClipboard = (direction: HostProfile['clipboardDirection']) => direction === 'bidirectional' || direction === 'remoteToLocal';

/** One owner per active session. No clipboard payload is persisted or logged. */
export function createClipboardController(deps: Dependencies) {
  let disposed = false;
  let busy = false;
  let sending = false;
  let receiving = false;
  let revision = 0;
  let received: (() => void) | undefined;
  let receiveFailed: (() => void) | undefined;
  let writeTail = Promise.resolve();
  const report = (kind: ClipboardState['kind'], message: string) => { if (!disposed) deps.state({ kind, message }); };
  async function bounded<T>(work: Promise<T>): Promise<T> {
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      return await Promise.race([work, new Promise<never>((_, reject) => { timer = setTimeout(() => reject(new Error('Clipboard operation timed out. Retry resync; reconnect if the remote channel remains unresponsive.')), 10000); })]);
    } finally { clearTimeout(timer); }
  }
  // The announcement on entering the session, so a paste right after it can wait for it.
  let quietRun: Promise<void> | null = null;
  // What both sides last held, so entering the session does not send back
  // what just came from the remote (that would drop its richer formats).
  let lastSynced: string | undefined;
  const key = (payload: ClipboardPayload) => typeof payload === 'string' ? `text:${payload.replace(/\r\n/g, '\n')}` : `png:${payload.png}`;
  return {
    /**
     * Announce the local clipboard to the remote. `paste` also pastes there
     * (Ctrl+V in the session). `quiet` is the announcement on entering the
     * session: no status messages, and nothing sent when the remote already
     * holds the same content.
     */
    async toRemote(paste = false, quiet = false) {
      if (disposed) return;
      if (busy) {
        if (quiet || !quietRun) return;
        await quietRun;
        if (disposed || busy) return;
      }
      const say = (kind: ClipboardState['kind'], message: string) => { if (!quiet) report(kind, message); };
      if (!sendsClipboard(deps.direction)) { say('error', 'Sending clipboard is disabled for this session.'); return; }
      busy = true; sending = true; const current = ++revision;
      const run = (async () => {
        say('busy', 'Reading local clipboard…');
        try {
          const text = await bounded(deps.read());
          if (disposed || current !== revision) return;
          validateClipboardPayload(text);
          if (quiet && lastSynced === key(text)) return;
          say('busy', 'Waiting for remote clipboard acknowledgement…');
          await bounded(deps.publish(text));
          if (disposed || current !== revision) return;
          lastSynced = key(text);
          say('accepted', 'Remote accepted clipboard formats.');
          if (paste) await deps.paste();
        } catch (error) { if (current === revision) say('error', error instanceof Error ? error.message : typeof error === 'string' ? error : 'Clipboard transfer failed. Retry resync.'); }
        finally { if (current === revision) { busy = false; sending = false; } }
      })();
      if (quiet) quietRun = run;
      try { await run; } finally { if (quietRun === run) quietRun = null; }
    },
    async fromRemote() {
      if (disposed || busy) return;
      if (!receivesClipboard(deps.direction)) { report('error', 'Receiving clipboard is disabled for this session.'); return; }
      busy = true; receiving = true;
      report('busy', 'Requesting remote clipboard…');
      const applied = new Promise<void>((resolve, reject) => { received = resolve; receiveFailed = () => reject(new Error('Cannot write the local clipboard. Retry resync from remote.')); });
      try { await bounded(Promise.all([deps.request(), applied])); }
      catch (error) { report('error', error instanceof Error ? error.message : typeof error === 'string' ? error : 'Remote clipboard request failed.'); }
      finally { busy = false; receiving = false; received = undefined; receiveFailed = undefined; }
    },
    async receive(text: ClipboardPayload) {
      if (disposed || !receivesClipboard(deps.direction)) return;
      if (!receiving && deps.allowIncoming && !deps.allowIncoming()) return;
      // A remote event during local publication must not overwrite what is being sent.
      if (sending) return;
      const current = ++revision;
      try {
        validateClipboardPayload(text);
        const write = writeTail.then(async () => { if (!disposed && current === revision) await deps.write(text); });
        writeTail = write.catch(() => {});
        await bounded(write);
        if (!disposed && current === revision) { lastSynced = key(text); report('copied', 'Remote content copied to local clipboard.'); received?.(); }
      } catch { if (current === revision) { receiveFailed?.(); report('error', 'Cannot write the local clipboard. Retry resync from remote.'); } }
    },
    fail(message: string) { report('error', message); },
    dispose() { disposed = true; revision++; },
  };
}
export type ClipboardController = ReturnType<typeof createClipboardController>;

function validateClipboardPayload(payload: ClipboardPayload) {
  if (typeof payload === 'string') {
    if (new TextEncoder().encode(payload).length > 1024 * 1024) throw new Error('Clipboard text exceeds the 1 MiB limit.');
  } else if (typeof payload?.png !== 'string' || payload.png.length > Math.ceil(16 * 1024 * 1024 / 3) * 4) {
    throw new Error('Clipboard image exceeds the 16 MiB PNG limit.');
  }
}
