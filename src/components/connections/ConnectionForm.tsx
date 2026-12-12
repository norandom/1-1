import { useMemo, useState } from 'react';
import { Zap, Check } from 'lucide-react';
import type { ConnectionConfig } from '../../types';
import { useConnectionStore } from '../../stores/connectionStore';
import { useSettingsStore } from '../../stores/settingsStore';
import { useLibraryStore, selectNewConnectionDestination, selectIsWriteBlocked } from '../../stores/libraryStore';
import { useToastStore } from '../../stores/toastStore';
import * as tauri from '../../lib/tauri';
import { RECOVERY_BLOCKED_MESSAGE } from '../../lib/recovery';
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from '@/components/ui/dialog';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { Button } from '@/components/ui/button';
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select';
import { Separator } from '@/components/ui/separator';
import { HostProfileFields } from './HostProfileFields';
import { FolderShareSummary } from './FolderShareSummary';
import { DEFAULT_ACCENT, accentOrDefault } from '../../lib/color-accent';
import { normalizeHostProfile } from '../../lib/host-profile';

interface Props {
  connection: ConnectionConfig | null;
  onClose: () => void;
}

const PRESET_COLORS = [
  DEFAULT_ACCENT, '#ec4899', '#f59e0b', '#22c55e', '#06b6d4', '#f43f5e',
];

const RESOLUTIONS = [
  '1920x1080', '1600x900', '1366x768', '1280x720', '2560x1440', '3840x2160',
];

export function ConnectionForm({ connection, onClose }: Props) {
  const createConnection = useConnectionStore((s) => s.createConnection);
  const updateConnection = useConnectionStore((s) => s.updateConnection);
  const fetchTree = useLibraryStore((s) => s.fetchTree);
  const defaultPort = useSettingsStore((s) => s.settings.defaultPort);
  const addToast = useToastStore((s) => s.addToast);
  // Task 8.2 (Req 10.1): create files into the selected library/folder
  // (a selected connection files next to it); null = backend default.
  // Raw slice + useMemo (NOT a direct derived selector: unstable snapshots
  // loop useSyncExternalStore — see ConnectionTree for the full note).
  const tree = useLibraryStore((s) => s.tree);
  const selectedNodeId = useLibraryStore((s) => s.selectedNodeId);
  const destination = useMemo(
    () => selectNewConnectionDestination({ tree, selectedNodeId }),
    [tree, selectedNodeId]
  );
  // Task 8.7 (Req 10.12): every entry point to this form is gated while
  // write-blocked; this guard makes the save itself airtight too.
  const mutationsBlocked = useLibraryStore(selectIsWriteBlocked);

  const isEdit = !!connection;

  const [name, setName] = useState(connection?.name ?? '');
  const [host, setHost] = useState(connection?.host ?? '');
  const [port, setPort] = useState(connection?.port ?? defaultPort);
  const [username, setUsername] = useState(connection?.username ?? '');
  const [password, setPassword] = useState(connection?.password ?? '');
  const [domain, setDomain] = useState(connection?.domain ?? '');
  const [colorAccent, setColorAccent] = useState(() => accentOrDefault(connection?.colorAccent));
  const [tagsInput, setTagsInput] = useState(connection?.tags.join(', ') ?? '');
  const [fontSmoothing, setFontSmoothing] = useState(connection?.fontSmoothing ?? true);
  const [hostProfile, setHostProfile] = useState(() => normalizeHostProfile(connection?.hostProfile));
  const [resolution, setResolution] = useState(
    connection ? `${connection.displayWidth ?? 1920}x${connection.displayHeight ?? 1080}` : '1920x1080'
  );
  const [testResult, setTestResult] = useState<'idle' | 'testing' | 'success' | 'fail'>('idle');
  const [isSubmitting, setIsSubmitting] = useState(false);
  const [errors, setErrors] = useState<Record<string, string>>({});

  const validate = (): boolean => {
    const errs: Record<string, string> = {};
    if (!name.trim()) errs.name = 'Name is required';
    if (!host.trim()) errs.host = 'Host is required';
    if (!port || port < 1 || port > 65535) errs.port = 'Invalid port';
    if (!username.trim()) errs.username = 'Username is required';
    setErrors(errs);
    return Object.keys(errs).length === 0;
  };

  const handleSubmit = async () => {
    // Task 8.7 (Req 10.12): no create/update may leave the client while
    // the store is in recovery.
    if (mutationsBlocked) {
      addToast({ message: RECOVERY_BLOCKED_MESSAGE, type: 'error' });
      return;
    }
    if (!validate() || isSubmitting) return;
    const parts = resolution.split('x').map(Number);
    let w = parts[0], h = parts[1];
    if (isNaN(w) || isNaN(h)) { w = 1920; h = 1080; }
    const tags = tagsInput.split(',').map((t) => t.trim()).filter(Boolean);

    setIsSubmitting(true);
    try {
      if (isEdit && connection) {
        // Edit keeps the connection in its own library/folder — moving is
        // the dedicated move action (task 8.4), never a save side effect.
        await updateConnection(connection.id, { name, host, port, username, password: password || undefined, domain, colorAccent, tags, displayWidth: w, displayHeight: h, fontSmoothing, hostProfile, libraryId: connection.libraryId, folderId: connection.folderId ?? null });
      } else {
        await createConnection({ name, host, port, username, password: password || undefined, domain, colorAccent, tags, displayWidth: w, displayHeight: h, fontSmoothing, hostProfile, lastConnectedAt: undefined, libraryId: destination?.libraryId, folderId: destination?.folderId });
      }
      // The tree also supplies dashboard membership, names and tag filters.
      await fetchTree();
      addToast({ message: 'Connection saved', type: 'success' });
      onClose();
    } catch (e) {
      addToast({ message: e instanceof Error ? e.message : 'Failed to save', type: 'error' });
    } finally {
      setIsSubmitting(false);
    }
  };

  const handleTest = async () => {
    if (!host || !port) return;
    setTestResult('testing');
    try {
      const ok = await tauri.testConnection(host, port);
      setTestResult(ok ? 'success' : 'fail');
    } catch { setTestResult('fail'); }
  };

  return (
    <Dialog open onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent className="sm:max-w-[520px]">
        {/* Accent strip */}
        <div className="absolute top-0 left-0 right-0 h-1 rounded-t-xl" style={{ background: colorAccent }} />

        <DialogHeader>
          <DialogTitle>{isEdit ? 'Edit Connection' : 'New Connection'}</DialogTitle>
          <DialogDescription>
            {isEdit
              ? 'Update the connection details below.'
              : destination
                ? `Enter the details for your remote desktop connection. Saving into: ${destination.label}.`
                : 'Enter the details for your remote desktop connection.'}
          </DialogDescription>
        </DialogHeader>

        {/* Form body */}
        <div className="grid gap-5 py-2 max-h-[55vh] overflow-y-auto pr-1">
          {/* Connection Name */}
          <div className="grid gap-2">
            <Label htmlFor="name">Connection Name</Label>
            <Input id="name" value={name} onChange={(e) => setName(e.target.value)} placeholder="My Server" />
            {errors.name && <p className="text-xs text-destructive">{errors.name}</p>}
          </div>

          {/* Host + Port */}
          <div className="grid grid-cols-[1fr_100px] gap-3">
            <div className="grid gap-2">
              <Label htmlFor="host">Host</Label>
              <Input id="host" value={host} onChange={(e) => setHost(e.target.value)} placeholder="192.168.1.100" maxLength={253} />
              {errors.host && <p className="text-xs text-destructive">{errors.host}</p>}
            </div>
            <div className="grid gap-2">
              <Label htmlFor="port">Port</Label>
              <Input id="port" type="number" value={port} onChange={(e) => setPort(Number(e.target.value))} />
              {errors.port && <p className="text-xs text-destructive">{errors.port}</p>}
            </div>
          </div>

          {/* Username + Domain */}
          <div className="grid grid-cols-[1fr_150px] gap-3">
            <div className="grid gap-2">
              <Label htmlFor="username">Username</Label>
              <Input id="username" value={username} onChange={(e) => setUsername(e.target.value)} placeholder="admin" />
              {errors.username && <p className="text-xs text-destructive">{errors.username}</p>}
            </div>
            <div className="grid gap-2">
              <Label htmlFor="domain">Domain</Label>
              <Input id="domain" value={domain} onChange={(e) => setDomain(e.target.value)} placeholder="WORKGROUP" />
            </div>
          </div>

          {/* Password */}
          <div className="grid gap-2">
            <Label htmlFor="password">Password</Label>
            {hostProfile.savePassword
              ? <Input id="password" type="password" value={password} onChange={(e) => setPassword(e.target.value)} placeholder={isEdit ? 'Leave empty to keep the saved password' : 'Enter password'} />
              : <p id="password" className="text-xs text-muted-foreground">1-1 asks for the password when you connect and keeps it only for that session.</p>}
            <label className="flex items-center gap-2 text-sm">
              <input type="checkbox" checked={hostProfile.savePassword} onChange={(e) => setHostProfile({ ...hostProfile, savePassword: e.target.checked })} />
              Save password in the system keychain
            </label>
            {isEdit && !hostProfile.savePassword && normalizeHostProfile(connection?.hostProfile).savePassword && <p className="text-xs text-muted-foreground">Saving removes the stored password from the keychain.</p>}
          </div>

          <Separator />

          {/* Accent Color */}
          <div className="grid gap-2">
            <Label>Accent Color</Label>
            <div className="flex items-center gap-2.5">
              {PRESET_COLORS.map((c) => (
                <button
                  key={c}
                  onClick={() => setColorAccent(c)}
                  className="w-8 h-8 rounded-full border-2 transition-all hover:scale-110 flex items-center justify-center"
                  style={{
                    background: c,
                    borderColor: colorAccent === c ? 'white' : 'transparent',
                  }}
                >
                  {colorAccent === c && <Check className="size-3.5 text-white drop-shadow" />}
                </button>
              ))}
            </div>
          </div>

          {/* Tags */}
          <div className="grid gap-2">
            <Label htmlFor="tags">Tags</Label>
            <Input id="tags" value={tagsInput} onChange={(e) => setTagsInput(e.target.value)} placeholder="production, web-server" />
          </div>

          <HostProfileFields profile={hostProfile} fontSmoothing={fontSmoothing} onChange={(profile, smoothing) => { setHostProfile(profile); setFontSmoothing(smoothing); }} />

          {connection && <FolderShareSummary id={connection.id} name={connection.name} />}

          {/* Resolution */}
          <div className="grid gap-2">
            <Label>Saved fixed resolution</Label>
            <Select value={resolution} onValueChange={setResolution}>
              <SelectTrigger>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {RESOLUTIONS.map((r) => (
                  <SelectItem key={r} value={r}>{r}</SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
        </div>

        {/* Footer */}
        <Separator />
        <div className="flex items-center justify-between pt-1">
          <Button variant="outline" size="sm" onClick={handleTest} disabled={!host || !port}>
            <Zap className="size-3.5" />
            {testResult === 'testing' ? 'Testing...' : testResult === 'success' ? 'Connected!' : testResult === 'fail' ? 'Failed' : 'Test Connection'}
          </Button>
          <div className="flex items-center gap-2">
            <Button variant="ghost" size="sm" onClick={onClose}>Cancel</Button>
            <Button size="sm" onClick={handleSubmit} disabled={isSubmitting}>
              {isSubmitting ? 'Saving...' : isEdit ? 'Save Changes' : 'Create Connection'}
            </Button>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}
