import { ShieldAlert } from 'lucide-react';
import { useInRouterContext, useLocation } from 'react-router-dom';
import { sessionRouteIdFromPath } from '../../lib/session-route';
import { useSessionStore } from '../../stores/sessionStore';
import type { SessionInfo } from '../../types';

const LEGACY_CONFIRMED_TEXT =
  'Legacy security, weak encryption. Host identity confirmed.';
const LEGACY_UNCONFIRMED_TEXT =
  "Legacy security, weak encryption. Host identity not confirmed: no password was sent. Review the host's identity to sign in automatically.";

function legacySecurityText(session: SessionInfo | null | undefined): string | null {
  if (!session || session.status !== 'connected') return null;
  if (session.security?.mode !== 'legacy') return null;
  return session.security.identity === 'confirmed'
    ? LEGACY_CONFIRMED_TEXT
    : LEGACY_UNCONFIRMED_TEXT;
}

function SecurityStatusView({ session }: { session: SessionInfo | null | undefined }) {
  const text = legacySecurityText(session);
  if (!text) return null;
  return (
    <span
      role="status"
      title={text}
      className="flex h-5 min-w-0 items-center gap-1 px-1 text-[10px] font-medium text-amber-700 dark:text-[var(--color-warning)]"
    >
      <ShieldAlert size={11} className="shrink-0" aria-hidden="true" />
      <span className="truncate">{text}</span>
    </span>
  );
}

function RouterSecurityStatus() {
  const { pathname } = useLocation();
  const routeId = sessionRouteIdFromPath(pathname);
  const session = useSessionStore((state) =>
    routeId ? state.sessions.get(routeId) : undefined,
  );
  return <SecurityStatusView session={session} />;
}

function StoreSecurityStatus() {
  const active = useSessionStore((state) => state.activeSessionId);
  const session = useSessionStore((state) =>
    active ? state.sessions.get(active) : undefined,
  );
  return <SecurityStatusView session={session} />;
}

/**
 * Legacy security status for the active session (spec security-hardening 2.10, 2.11).
 * Renders nothing for TLS sessions, non-connected sessions, or non-session routes.
 */
export function SecurityStatus({ session }: { session?: SessionInfo | null }) {
  const inRouter = useInRouterContext();
  if (session !== undefined) {
    return <SecurityStatusView session={session} />;
  }
  return inRouter ? <RouterSecurityStatus /> : <StoreSecurityStatus />;
}
