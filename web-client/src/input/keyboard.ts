import { readPreference, writePreference } from '../core/preferences';
import { WebHaptics } from 'web-haptics';
import { i18n } from '../core/i18n';
import { ButtonFeedbackController } from '../ui/button-feedback';

const REPEATABLE_KEYS = new Set(['up', 'down', 'left', 'right', 'backspace']);
const MODIFIER_BITS: Record<string, number> = { ctrl: 1, shift: 2, alt: 4, win: 8 };

interface KeyboardCallbacks {
    onText: (text: string) => boolean | void;
    onKeyAction: (key: string, modifierMask?: number) => void;
}
interface InputPanel {
    panel: HTMLElement; composer: HTMLElement; draft: HTMLInputElement;
    send: HTMLButtonElement; feedback: HTMLElement; modeButtons: NodeListOf<HTMLButtonElement>;
}
type InputMode = 'realtime' | 'draft';

export class KeyboardHandler {
    private isComposing = false;
    private committedComposition: string | null = null;
    private compositionTimer: number | null = null;
    private isOpen = false;
    private focusSuspended = false;
    private activeModifiers = 0;
    private inputMode: InputMode = 'realtime';

    private inputEl: HTMLInputElement;
    private toggleBtn: HTMLElement;
    private fnPanelEl: HTMLElement;
    private callbacks: KeyboardCallbacks;
    private haptics: WebHaptics;
    private panel?: InputPanel;
    private fnFeedback?: ButtonFeedbackController;

    constructor(
        inputEl: HTMLInputElement, toggleBtn: HTMLElement, fnPanelEl: HTMLElement,
        callbacks: KeyboardCallbacks, haptics: WebHaptics, panel?: InputPanel
    ) {
        this.inputEl = inputEl; this.toggleBtn = toggleBtn; this.fnPanelEl = fnPanelEl;
        this.callbacks = callbacks; this.haptics = haptics; this.panel = panel;
        this.initListeners();
        this.initFnKeys();
        if (panel) this.initPanel(panel);
    }

    public toggle(show?: boolean) {
        if (!this.toggleBtn.closest('.native-haptic-target')) this.haptics.trigger('light');
        this.setOpen(show ?? !this.isOpen);
    }
    public close() { this.setOpen(false); }
    public isOpenState() { return this.isOpen; }
    public getActiveModifiers() { return this.activeModifiers; }
    private currentInput() { return this.inputMode === 'draft' && this.panel ? this.panel.draft : this.inputEl; }
    public restoreFocus() { if (this.isOpen && !this.focusSuspended) this.currentInput().focus({ preventScroll: true }); }
    public suspendFocus() { this.focusSuspended = true; this.fnFeedback?.reset(); this.currentInput().blur(); }
    public resumeFocus() { this.focusSuspended = false; this.restoreFocus(); }

    private setOpen(show: boolean) {
        this.isOpen = show;
        const key = show ? 'input.close' : 'input.open';
        this.toggleBtn.classList.toggle('active', show);
        this.toggleBtn.setAttribute('aria-expanded', String(show));
        this.toggleBtn.setAttribute('data-i18n-aria', key);
        this.toggleBtn.setAttribute('aria-label', i18n.t(key));
        document.getElementById('app')?.classList.toggle('typing', show);
        if (this.panel) this.panel.panel.hidden = !show;
        if (show) this.restoreFocus(); else this.currentInput().blur();
    }

    private keepFocusPointerDown = (e: Event) => {
        if (!(e.target as HTMLElement).classList.contains('native-haptic-switch')) e.preventDefault();
    };

    private initPanel(panel: InputPanel) {
        this.inputMode = readPreference('remote-mouse-input-mode') === 'draft' ? 'draft' : 'realtime';
        this.renderInputMode();
        panel.modeButtons.forEach(btn => btn.addEventListener('click', () => {
            if (btn.dataset.inputMode === 'realtime' || btn.dataset.inputMode === 'draft') this.setInputMode(btn.dataset.inputMode);
        }));
        panel.send.addEventListener('pointerdown', this.keepFocusPointerDown);
        panel.send.addEventListener('click', () => {
            if (this.isComposing || this.inputMode !== 'draft' || !panel.draft.value) return this.restoreFocus();
            if (this.callbacks.onText(panel.draft.value) !== false) {
                panel.draft.value = ''; panel.feedback.textContent = ''; panel.feedback.removeAttribute('data-i18n');
            } else {
                panel.feedback.setAttribute('data-i18n', 'input.not_sent');
                panel.feedback.textContent = i18n.t('input.not_sent');
            }
            this.restoreFocus();
        });
        panel.draft.addEventListener('compositionstart', () => { this.isComposing = true; });
        panel.draft.addEventListener('compositionend', () => { this.isComposing = false; });
        panel.draft.addEventListener('keydown', e => {
            if (!this.isComposing && !e.isComposing && e.key === 'Enter') { e.preventDefault(); this.keyAction('enter'); }
        });
        panel.draft.addEventListener('input', () => { panel.feedback.textContent = ''; panel.feedback.removeAttribute('data-i18n'); });
    }

    public setInputMode(mode: InputMode) {
        if (mode === this.inputMode) return;
        this.currentInput().blur();
        this.isComposing = false;
        this.clearComposition();
        this.inputEl.value = '';
        this.inputMode = mode;
        writePreference('remote-mouse-input-mode', mode);
        this.renderInputMode();
        this.restoreFocus();
    }

    private renderInputMode() {
        if (!this.panel) return;
        this.panel.composer.hidden = this.inputMode !== 'draft';
        this.panel.panel.classList.toggle('draft-mode', this.inputMode === 'draft');
        this.panel.modeButtons.forEach(b => b.setAttribute('aria-pressed', String(b.dataset.inputMode === this.inputMode)));
    }

    private clearComposition() {
        if (this.compositionTimer !== null) window.clearTimeout(this.compositionTimer);
        this.compositionTimer = null; this.committedComposition = null;
    }

    private keyAction(key: string) {
        this.callbacks.onKeyAction(key, this.activeModifiers);
        this.resetModifiers();
    }

    private initListeners() {
        this.toggleBtn.addEventListener('pointerdown', this.keepFocusPointerDown);
        this.toggleBtn.addEventListener('click', e => { e.stopPropagation(); this.toggle(); });
        this.inputEl.addEventListener('compositionstart', () => { this.clearComposition(); this.isComposing = true; });
        this.inputEl.addEventListener('compositionend', e => {
            this.isComposing = false;
            if (this.inputMode !== 'realtime') return;
            if (e.data) {
                this.callbacks.onText(e.data);
                this.committedComposition = e.data;
                this.compositionTimer = window.setTimeout(() => this.clearComposition(), 0);
            }
            this.inputEl.value = '';
        });
        this.inputEl.addEventListener('input', e => {
            const ev = e as InputEvent;
            if (this.isComposing || ev.isComposing || this.inputMode !== 'realtime') return;
            const text = ev.data ?? this.inputEl.value;
            if (text && text === this.committedComposition) { this.clearComposition(); this.inputEl.value = ''; return; }
            this.clearComposition();
            if (text) {
                if (this.activeModifiers && text.length === 1) this.keyAction(text.toLowerCase());
                else this.callbacks.onText(text);
            }
            this.inputEl.value = '';
        });
        this.inputEl.addEventListener('beforeinput', e => {
            const ev = e as InputEvent;
            if (this.isComposing || ev.isComposing || this.inputMode !== 'realtime') return;
            if (ev.inputType === 'deleteContentBackward' || ev.inputType === 'deleteContentForward') {
                e.preventDefault();
                this.keyAction(ev.inputType === 'deleteContentBackward' ? 'backspace' : 'delete');
            }
        });
        this.inputEl.addEventListener('keydown', e => {
            if (this.isComposing || e.isComposing || this.inputMode !== 'realtime') return;
            const key = { Backspace: 'backspace', Delete: 'delete', Enter: 'enter' }[e.key];
            if (key) { e.preventDefault(); this.keyAction(key); }
        });
    }

    private activateFnButton(target: HTMLElement) {
        this.restoreFocus();
        const mod = target.getAttribute('data-modifier'), key = target.getAttribute('data-key');
        if (mod && MODIFIER_BITS[mod]) {
            this.activeModifiers ^= MODIFIER_BITS[mod];
            const on = !!(this.activeModifiers & MODIFIER_BITS[mod]);
            target.classList.toggle('active', on);
            target.setAttribute('aria-pressed', String(on));
        } else if (key) this.keyAction(key);
    }

    private initFnKeys() {
        this.fnFeedback = new ButtonFeedbackController(this.fnPanelEl, {
            resolveButton: target => this.getFnButton(target),
            isRepeatable: btn => {
                const key = btn.getAttribute('data-key');
                return key !== null && REPEATABLE_KEYS.has(key);
            },
            shouldAfterglow: btn => !btn.hasAttribute('data-modifier'),
            onSlopActivate: btn => this.activateFnButton(btn),
            onRepeat: btn => {
                const key = btn.getAttribute('data-key');
                if (!key) return false;
                this.restoreFocus();
                this.callbacks.onKeyAction(key, this.activeModifiers);
                return true;
            },
            onRepeatEnd: () => { if (this.activeModifiers) this.resetModifiers(); },
            onHaptic: () => this.haptics.trigger('light'),
        });
        this.fnPanelEl.addEventListener('click', e => {
            const target = this.getFnButton(e.target);
            if (!target || target.hasAttribute('disabled') || target.closest('[hidden]')) return;
            if (this.fnFeedback?.consumeSuppressedClick(target)) return;
            this.fnFeedback?.flashAfterglow(target);
            this.activateFnButton(target);
        });
    }

    private getFnButton(target: EventTarget | null): HTMLElement | null {
        if (!(target instanceof Element)) return null;
        return target.closest<HTMLElement>('.fn-btn') ?? target.closest('.native-haptic-target')?.querySelector<HTMLElement>('.fn-btn') ?? null;
    }

    public resetModifiers() {
        this.fnFeedback?.reset();
        this.activeModifiers = 0;
        this.fnPanelEl.querySelectorAll('.modifier').forEach(el => { el.classList.remove('active'); el.setAttribute('aria-pressed', 'false'); });
    }
}
