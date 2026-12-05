import { useEffect, useState } from 'react';
import { Button } from '@/components/ui/button';
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from '@/components/ui/dialog';
import { Label } from '@/components/ui/label';
import { openh264Download, openh264Remove, openh264Status, type OpenH264Status } from '@/lib/tauri';
import {
  CISCO_ATTRIBUTION,
  openH264Actions,
  openH264DownloadConfirmation,
  openH264StateLabel,
} from '@/lib/openh264';

/** Cisco's OpenH264: status, Download after a confirmation, Remove (requirements 5.2, 5.4). */
export function H264DecoderSetting() {
  const [status, setStatus] = useState<OpenH264Status | null>(null);
  const [busy, setBusy] = useState<'downloading' | 'removing' | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [confirming, setConfirming] = useState(false);

  useEffect(() => {
    let live = true;
    openh264Status().then(
      (next) => { if (live) setStatus(next); },
      (reason) => { if (live) setError(String(reason)); },
    );
    return () => { live = false; };
  }, []);

  async function run(phase: 'downloading' | 'removing', action: () => Promise<OpenH264Status>) {
    setBusy(phase);
    setError(null);
    try {
      setStatus(await action());
    } catch (reason) {
      setError(String(reason));
    } finally {
      setBusy(null);
    }
  }

  const actions = openH264Actions(status);
  const confirmation = status?.state === 'notInstalled' ? openH264DownloadConfirmation(status) : null;
  const path = status?.state === 'installed' || status?.state === 'mismatch' ? status.path : undefined;

  return (
    <>
      <div className="flex items-center justify-between gap-4">
        <div className="space-y-0.5">
          <Label className="text-sm font-medium">H.264 decoder (Cisco OpenH264)</Label>
          <p className="text-[11px] text-muted-foreground">
            Hosts set to H.264 use it. {CISCO_ATTRIBUTION}
          </p>
          <p
            role="status"
            aria-live="polite"
            title={path}
            className={`text-[11px] ${status?.state === 'mismatch' ? 'text-destructive' : 'text-muted-foreground'}`}
          >
            {busy === 'downloading' ? 'Downloading…' : busy === 'removing' ? 'Removing…' : openH264StateLabel(status)}
          </p>
          {error && <p role="alert" className="text-[11px] text-destructive">{error}</p>}
        </div>
        <div className="flex shrink-0 gap-2">
          {actions.download && (
            <Button variant="outline" size="sm" disabled={busy !== null} onClick={() => setConfirming(true)}>
              Download
            </Button>
          )}
          {actions.remove && (
            <Button variant="outline" size="sm" disabled={busy !== null} onClick={() => void run('removing', openh264Remove)}>
              Remove
            </Button>
          )}
        </div>
      </div>

      <Dialog open={confirming && confirmation !== null} onOpenChange={(open) => { if (!open) setConfirming(false); }}>
        <DialogContent className="max-w-sm">
          <DialogHeader>
            <DialogTitle>{confirmation?.title}</DialogTitle>
            <DialogDescription asChild>
              <div className="space-y-2">
                {confirmation?.lines.map((line) => <p key={line}>{line}</p>)}
              </div>
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="outline" onClick={() => setConfirming(false)}>Cancel</Button>
            <Button
              onClick={() => {
                setConfirming(false);
                void run('downloading', openh264Download);
              }}
            >
              Download
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  );
}
