import { useState } from 'react';
import { ShieldAlert } from 'lucide-react';
import { Button } from '@/components/ui/button';
import type { IdentityRefusal } from '../../types';
import { ServerIdentityDialog } from '../connections/ServerIdentityDialog';

export interface IdentityRefusalPanelProps {
  refusal: IdentityRefusal;
  connectionId: string;
  connectionName: string;
  onConnectAgain: () => void;
}

function refusalKey(connectionId: string, refusal: IdentityRefusal): string {
  switch (refusal.cause) {
    case 'unconfirmed':
      return `${connectionId}|unconfirmed|${refusal.endpoint}|${refusal.kind}|${refusal.observedFingerprint}`;
    case 'changed':
      return `${connectionId}|changed|${refusal.endpoint}|${refusal.kind}|${refusal.observedFingerprint ?? ''}|${refusal.confirmedFingerprint ?? ''}`;
    case 'storeUnreadable':
      return `${connectionId}|storeUnreadable|${refusal.endpoint}`;
  }
}

function refusalCopy(refusal: IdentityRefusal): { title: string; message: string } {
  switch (refusal.cause) {
    case 'unconfirmed':
      return {
        title: 'Server identity not confirmed',
        message: 'No server identity is confirmed for this host yet, and its certificate is not trusted for this address.',
      };
    case 'changed':
      return {
        title: 'Server identity changed',
        message: refusal.observedFingerprint !== null
          ? 'The server identity changed: this host presented a different key from the confirmed identity.'
          : 'The server identity changed or uses a different key kind than the confirmed identity for this host.',
      };
    case 'storeUnreadable':
      return {
        title: 'Saved server identities could not be read',
        message: `Saved server identities for ${refusal.endpoint} could not be read, so this connection was refused.`,
      };
  }
}

export function IdentityRefusalPanel({
  refusal,
  connectionId,
  connectionName,
  onConnectAgain,
}: IdentityRefusalPanelProps) {
  const currentKey = refusalKey(connectionId, refusal);
  const [reviewingKey, setReviewingKey] = useState<string | null>(null);
  const [confirmedKey, setConfirmedKey] = useState<string | null>(null);
  const reviewing = reviewingKey === currentKey;
  const confirmed = confirmedKey === currentKey;
  const { title, message } = refusalCopy(refusal);

  if (refusal.cause === 'storeUnreadable') {
    return (
      <div
        role="alert"
        data-local-input="true"
        className="w-full max-w-lg rounded-2xl border border-[var(--color-border)] bg-[var(--color-surface-1)] p-6 shadow-lg"
      >
        <div className="flex items-start gap-3">
          <div className="flex h-10 w-10 shrink-0 items-center justify-center rounded-xl bg-[var(--color-surface-2)]">
            <ShieldAlert size={20} className="text-[var(--color-danger)]" aria-hidden="true" />
          </div>
          <div className="min-w-0 flex-1 space-y-2">
            <h2 className="text-sm font-semibold text-[var(--color-text-primary)]">{title}</h2>
            <p className="text-xs leading-relaxed text-[var(--color-text-secondary)]">{message}</p>
          </div>
        </div>
        <div className="mt-5 flex items-center justify-end gap-2">
          <Button type="button" onClick={onConnectAgain}>
            Connect again
          </Button>
        </div>
      </div>
    );
  }

  const confirmedFingerprint = refusal.cause === 'changed' ? refusal.confirmedFingerprint : null;
  const observedFingerprint = refusal.observedFingerprint;

  return (
    <div
      role="alert"
      data-local-input="true"
      className="w-full max-w-lg rounded-2xl border border-[var(--color-border)] bg-[var(--color-surface-1)] p-6 shadow-lg"
    >
      <div className="flex items-start gap-3">
        <div className="flex h-10 w-10 shrink-0 items-center justify-center rounded-xl bg-[var(--color-surface-2)]">
          <ShieldAlert size={20} className="text-[var(--color-danger)]" aria-hidden="true" />
        </div>
        <div className="min-w-0 flex-1 space-y-2">
          <h2 className="text-sm font-semibold text-[var(--color-text-primary)]">{title}</h2>
          <p className="text-xs leading-relaxed text-[var(--color-text-secondary)]">{message}</p>
        </div>
      </div>

      <dl className="mt-4 grid gap-2 rounded-xl border border-[var(--color-border)] bg-[var(--color-surface-0)] p-3 text-xs">
        <div>
          <dt className="text-[var(--color-text-muted)]">Address</dt>
          <dd className="font-mono break-all text-[var(--color-text-primary)]">{refusal.endpoint}</dd>
        </div>
        {confirmedFingerprint !== null && (
          <div>
            <dt className="text-[var(--color-text-muted)]">Confirmed fingerprint</dt>
            <dd className="font-mono break-all text-[var(--color-text-primary)]">{confirmedFingerprint}</dd>
          </div>
        )}
        {observedFingerprint !== null && (
          <div>
            <dt className="text-[var(--color-text-muted)]">Presented fingerprint</dt>
            <dd className="font-mono break-all text-[var(--color-text-primary)]">{observedFingerprint}</dd>
          </div>
        )}
      </dl>

      {confirmed && (
        <p role="status" className="mt-3 text-xs text-[var(--color-text-secondary)]">
          Server identity confirmed. You can connect again now.
        </p>
      )}

      <div className="mt-5 flex items-center justify-end gap-2">
        {confirmed ? (
          <>
            <Button type="button" variant="outline" onClick={() => setReviewingKey(currentKey)}>
              Review server identity
            </Button>
            <Button type="button" onClick={onConnectAgain}>
              Connect again
            </Button>
          </>
        ) : (
          <Button type="button" onClick={() => setReviewingKey(currentKey)}>
            Review server identity
          </Button>
        )}
      </div>

      {reviewing && (
        <ServerIdentityDialog
          key={connectionId}
          id={connectionId}
          name={connectionName}
          onConfirmed={() => setConfirmedKey(currentKey)}
          onClose={() => setReviewingKey(null)}
        />
      )}
    </div>
  );
}
