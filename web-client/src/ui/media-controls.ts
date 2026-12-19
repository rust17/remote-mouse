import { encodeMedia, OP_MEDIA_QUERY, parseMediaMessage } from '../core/protocol';
import type { MediaAction, MediaResult, MediaSnapshot } from '../core/protocol';
import type { ControlMode } from '../input/touchpad';
import { i18n } from '../core/i18n';
import { VolumeToast } from './volume-toast';
import { installNativeHapticTargets } from './native-haptics';
import { ButtonFeedbackController } from './button-feedback';
import type { WebHaptics } from 'web-haptics';

const TIMEOUT = 3000;
const KNOWN_ERRORS = new Set(['input_permission', 'input_unsupported', 'drag_busy', 'audio_dependency', 'audio_permission', 'audio_no_device', 'audio_unavailable']);
const REPEATABLE_MEDIA = new Set<MediaAction>(['rewind', 'forward', 'volume_down', 'volume_up']);

export class MediaControls {
    private connected = false;
    private mode: ControlMode = 'computer';
    private snapshot: MediaSnapshot | null = null;
    private revision = -1;
    private nextId = 0;
    private pending = new Map<number, { action: MediaAction; started: number; timer: number }>();
    private completed = new Map<number, { started: number; showVolume: boolean }>();
    private volumeToast: VolumeToast;
    private poll: number | null = null;
    private nextQueryId = 0;
    private queries = new Map<number, { started: number; timer: number }>();
    private snapshotAt = 0;
    private expiryTimer: number | null = null;
    private feedback = 'media.unavailable';
    private lastCapabilities: MediaAction[] = [];
    private resumeUntil = 0;
    private resumeTimer: number | null = null;
    private queuedAction: MediaAction | null = null;
    private probeId: number | null = null;
    private probeTimer: number | null = null;

    private root: HTMLElement;
    private send: (data: ArrayBuffer | Uint8Array) => boolean;
    private buttonFeedback: ButtonFeedbackController;

    constructor(root: HTMLElement, send: (data: ArrayBuffer | Uint8Array) => boolean, keepFocus: () => void, haptics?: WebHaptics) {
        this.root = root;
        this.send = send;
        this.volumeToast = new VolumeToast(root.querySelector<HTMLElement>('#volume-toast')!);
        root.querySelector<HTMLButtonElement>('#btn-fullscreen')!.dataset.media = 'fullscreen';
        this.buttonFeedback = new ButtonFeedbackController(root, {
            resolveButton: target => this.getMediaButton(target),
            isInteractive: btn => !(btn as HTMLButtonElement).disabled && !btn.closest('[hidden]'),
            isRepeatable: btn => REPEATABLE_MEDIA.has(btn.dataset.media as MediaAction),
            onSlopActivate: btn => {
                this.activateMediaButton(btn as HTMLButtonElement);
                keepFocus();
            },
            onRepeat: btn => {
                const fired = this.activateMediaButton(btn as HTMLButtonElement);
                if (fired) keepFocus();
                return fired;
            },
            onHaptic: () => haptics?.trigger('light'),
        });
        this.buttons().forEach(btn => {
            btn.addEventListener('click', () => {
                if (this.buttonFeedback.consumeSuppressedClick(btn)) return;
                if (!btn.disabled) {
                    this.buttonFeedback.flashAfterglow(btn);
                    this.activateMediaButton(btn);
                }
                keepFocus();
            });
        });
        document.addEventListener('visibilitychange', () => { if (document.hidden) this.volumeToast.hide(); this.updatePolling(); });
        this.render();
    }

    private getMediaButton(target: EventTarget | null): HTMLButtonElement | null {
        if (!(target instanceof Element)) return null;
        return target.closest<HTMLButtonElement>('button[data-media]')
            ?? target.closest('.native-haptic-target')?.querySelector<HTMLButtonElement>('button[data-media]')
            ?? null;
    }

    private activateMediaButton(btn: HTMLButtonElement): boolean {
        if (btn.disabled) return false;
        const action = btn.dataset.media as MediaAction;
        if (this.resumeUntil > Date.now()) {
            this.queuedAction = action;
            this.feedback = 'media.waiting';
            this.render();
            return true;
        }
        if (!this.resumeUntil) {
            this.request(action);
            return true;
        }
        return false;
    }

    public beginResume() {
        this.endResume();
        this.resumeUntil = Date.now() + 1500;
        this.resumeTimer = window.setTimeout(() => { const missed = this.queuedAction !== null; this.endResume(); if (missed) this.showUnsent(); }, 1500);
        this.render();
    }

    public endResume() {
        this.clearProbe();
        if (this.resumeTimer !== null) clearTimeout(this.resumeTimer);
        this.resumeTimer = null; this.resumeUntil = 0; this.queuedAction = null;
        if (this.feedback === 'media.waiting') this.feedback = 'media.unsent';
        this.render();
    }

    public probe(reconnect: () => void) {
        if (!this.query()) return reconnect();
        this.probeId = this.nextQueryId;
        this.probeTimer = window.setTimeout(reconnect, 250);
    }

    private clearProbe() { if (this.probeTimer !== null) clearTimeout(this.probeTimer); this.probeTimer = null; this.probeId = null; }
    private showUnsent() { this.feedback = 'media.unsent'; this.render(); }
    private buttons() { return this.root.querySelectorAll<HTMLButtonElement>('button[data-media]'); }

    public setConnected(connected: boolean) {
        this.clearProbe();
        if (!connected) this.buttonFeedback.reset();
        this.connected = connected;
        this.snapshot = null; this.revision = -1; this.nextQueryId = 0; this.snapshotAt = 0;
        this.pending.forEach(p => clearTimeout(p.timer)); this.pending.clear(); this.completed.clear();
        this.queries.forEach(q => clearTimeout(q.timer)); this.queries.clear();
        if (this.expiryTimer !== null) clearTimeout(this.expiryTimer);
        if (!this.queuedAction && this.feedback !== 'media.unsent') this.feedback = connected ? 'media.detecting' : 'media.unavailable';
        this.render();
        if (connected) this.query();
        this.updatePolling();
    }

    public setMode(mode: ControlMode) {
        if (this.mode !== mode) { this.endResume(); this.buttonFeedback.reset(); }
        this.mode = mode;
        if (mode !== 'tv') this.volumeToast.hide();
        this.updatePolling();
    }

    private query() {
        if (!this.connected || !this.send(new Uint8Array([OP_MEDIA_QUERY]))) return false;
        const id = ++this.nextQueryId;
        const timer = window.setTimeout(() => {
            this.queries.delete(id);
            if (Date.now() - this.snapshotAt >= TIMEOUT) { this.snapshot = null; this.feedback = 'media.unavailable'; this.render(); }
        }, TIMEOUT);
        this.queries.set(id, { started: Date.now(), timer });
        return true;
    }

    private updatePolling() {
        if (this.poll !== null) clearInterval(this.poll);
        this.poll = null;
        if (this.connected && this.mode === 'tv' && !document.hidden) {
            if (this.queries.size === 0) this.query();
            this.poll = window.setInterval(() => this.query(), 1000);
        }
    }

    private request(action: MediaAction) {
        const id = this.nextId = (this.nextId + 1) >>> 0;
        if (!this.send(encodeMedia(action, id))) return this.showUnsent();
        const timer = window.setTimeout(() => { this.pending.delete(id); this.feedback = 'media.timeout'; this.render(); }, TIMEOUT);
        this.pending.set(id, { action, started: Date.now(), timer });
        this.feedback = 'media.sending';
        this.render();
    }

    public receive(raw: unknown) {
        if (!this.connected) return;
        const msg = parseMediaMessage(raw);
        if (!msg) return;
        if (msg.type === 'media_result') return this.result(msg);
        const now = Date.now();
        let showVolume = false;
        if (msg.requestId !== undefined) {
            const done = this.completed.get(msg.requestId);
            const started = done?.started ?? this.pending.get(msg.requestId)?.started;
            showVolume = done?.showVolume ?? false;
            this.completed.delete(msg.requestId);
            if (started === undefined || now - started >= TIMEOUT) return;
        } else {
            const q = msg.queryId !== undefined ? this.queries.get(msg.queryId) : undefined;
            if (!q) return;
            clearTimeout(q.timer); this.queries.delete(msg.queryId!);
            if (now - q.started >= TIMEOUT) return;
        }
        if (msg.revision <= this.revision) {
            if (showVolume && this.snapshot && this.mode === 'tv' && !document.hidden) this.volumeToast.show();
            return;
        }
        this.lastCapabilities = msg.capabilities;
        let queued: MediaAction | null = null;
        if (msg.queryId !== undefined && (this.probeId === null || msg.queryId >= this.probeId) && this.resumeUntil) {
            queued = this.queuedAction;
            const expired = Date.now() >= this.resumeUntil;
            this.endResume();
            if (queued && (expired || !msg.capabilities.includes(queued))) { queued = null; this.showUnsent(); }
        }
        this.snapshot = msg; this.snapshotAt = now; this.revision = msg.revision;
        if (this.feedback === 'media.detecting' || this.feedback === 'media.unavailable') this.feedback = 'media.hint';
        if (this.expiryTimer !== null) clearTimeout(this.expiryTimer);
        this.expiryTimer = window.setTimeout(() => { this.snapshot = null; this.feedback = 'media.unavailable'; this.render(); }, 4000);
        this.render();
        if (queued) this.request(queued);
        if (showVolume && this.mode === 'tv' && !document.hidden) this.volumeToast.show();
    }

    private result(res: MediaResult) {
        const pending = this.pending.get(res.requestId);
        if (!pending || pending.action !== res.action || Date.now() - pending.started >= TIMEOUT) return;
        const audio = ['volume_down', 'mute', 'volume_up'].includes(res.action);
        if ((res.status === 'verified' && !audio) || (res.status === 'issued' && audio)) return;
        clearTimeout(pending.timer); this.pending.delete(res.requestId);
        this.completed.set(res.requestId, { started: pending.started, showVolume: audio && res.status === 'verified' });
        if (this.completed.size > 32) this.completed.delete(this.completed.keys().next().value!);
        this.feedback = res.status === 'error' ? 'media.failed' : res.status === 'issued' ? 'media.issued' : 'media.verified';
        this.root.querySelector<HTMLElement>('#media-unavailable')!.title = this.reason(res.errorCode);
        this.render();
    }

    private reason(code?: string) {
        if (!code) return '';
        const key = KNOWN_ERRORS.has(code) ? `media.${code}` : 'media.execution_failed';
        return i18n.t(key as Parameters<typeof i18n.t>[0]);
    }

    private render() {
        const pendingActions = new Set([...this.pending.values()].map(p => p.action));
        const caps = this.resumeUntil ? this.lastCapabilities : this.snapshot?.capabilities;
        this.buttons().forEach(btn => {
            const action = btn.dataset.media as MediaAction;
            btn.disabled = !caps?.includes(action) || pendingActions.has(action) || this.queuedAction !== null;
            btn.title = this.reason(this.snapshot?.unavailable[action]);
            if (action === 'mute') {
                const muted = this.snapshot?.state.muted;
                btn.classList.toggle('active', muted === true);
                if (muted === null || muted === undefined) btn.removeAttribute('aria-pressed');
                else btn.setAttribute('aria-pressed', String(muted));
            }
            const overlay = btn.closest('.native-haptic-target')?.querySelector<HTMLInputElement>('.native-haptic-switch');
            if (overlay) overlay.disabled = btn.disabled;
        });
        const status = this.root.querySelector<HTMLElement>('#media-unavailable')!;
        status.classList.toggle('sr-only', this.feedback !== 'media.unsent' && this.feedback !== 'media.waiting');
        status.dataset.i18n = this.feedback;
        status.textContent = i18n.t(this.feedback as Parameters<typeof i18n.t>[0]);
        this.volumeToast.update(this.snapshot?.state ?? null);
        const reason = this.root.querySelector<HTMLElement>('#media-reason')!;
        const errors = [...new Set(Object.values(this.snapshot?.unavailable ?? {}).map(c => this.reason(c)))];
        reason.textContent = errors.join(' · ');
        reason.hidden = errors.length === 0;
        installNativeHapticTargets(this.root);
    }
}
