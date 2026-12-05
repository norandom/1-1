import type { HostProfile } from '../types';
import { isLocalInputTarget } from '../components/session/canvas-keyboard';
import { sendsClipboard } from './clipboard-controller';
export function subscribeClipboardInput(target: Window, documentTarget: Document, direction: HostProfile['clipboardDirection'], active: () => boolean, controller: { toRemote(paste?: boolean, quiet?: boolean): Promise<void> }) {
  const intercepted = new Set<string>();
  const remoteTarget = (target: EventTarget | null) => !isLocalInputTarget(target) && (target as HTMLElement | null)?.tagName === 'CANVAS';
  const down = (event: KeyboardEvent) => {
    const paste = ((event.ctrlKey || event.metaKey) && !event.altKey && !event.shiftKey && event.code === 'KeyV') || (event.shiftKey && !event.ctrlKey && event.code === 'Insert');
    if (!active() || !remoteTarget(event.target) || !paste || !sendsClipboard(direction)) return;
    event.preventDefault(); event.stopImmediatePropagation();
    intercepted.add(event.code);
    target.dispatchEvent(new Event('rdp-release-keys'));
    if (!event.repeat) void controller.toRemote(true);
  };
  const up = (event: KeyboardEvent) => {
    if (intercepted.delete(event.code)) { event.preventDefault(); event.stopImmediatePropagation(); }
  };
  const paste = (event: ClipboardEvent) => {
    if (!active() || !remoteTarget(event.target) || !sendsClipboard(direction)) return;
    event.preventDefault(); event.stopImmediatePropagation();
    if (intercepted.size) return;
    void controller.toRemote(true);
  };
  // Entering the session (focus on its canvas, or the window regaining focus
  // with the canvas focused) announces the local clipboard, as Microsoft's
  // client does on every local change. The server then pastes current content
  // with any key or menu (Ctrl+Shift+V in a terminal, right-click Paste); its
  // data is only sent when the server asks for it.
  const entered = (focused: EventTarget | null) => {
    if (active() && sendsClipboard(direction) && remoteTarget(focused)) void controller.toRemote(false, true);
  };
  const focusIn = (event: FocusEvent) => entered(event.target);
  const windowFocus = (event: Event) => { if (event.target === target) entered((documentTarget as Document).activeElement ?? null); };
  // One signal removes every listener. Removing the capture listeners one by
  // one did not take under Node 22 and 24 (CI's tests), only under Node 26.
  const listening = new AbortController();
  const capture = { capture: true, signal: listening.signal };
  documentTarget.addEventListener('focusin', focusIn as EventListener, capture);
  target.addEventListener('focus', windowFocus, { signal: listening.signal });
  target.addEventListener('keydown', down, capture);
  target.addEventListener('keyup', up, capture);
  documentTarget.addEventListener('paste', paste, capture);
  return () => listening.abort();
}
