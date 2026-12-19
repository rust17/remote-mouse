const REPEAT_DELAY_MS = 350;
const REPEAT_INTERVAL_MS = 105;
const AFTERGLOW_MS = 140;
const HALO_MS = 380;
const SUPPRESS_CLICK_MS = 400;
const SLOP_MIN_PX = 16;
const SLOP_RATIO = 0.35;

export interface ButtonFeedbackOptions {
    resolveButton: (target: EventTarget | null) => HTMLElement | null;
    isInteractive?: (btn: HTMLElement) => boolean;
    isRepeatable?: (btn: HTMLElement) => boolean;
    shouldAfterglow?: (btn: HTMLElement) => boolean;
    onSlopActivate: (btn: HTMLElement) => void;
    onRepeat?: (btn: HTMLElement) => boolean | void;
    onRepeatEnd?: (btn: HTMLElement) => void;
    onHaptic?: () => void;
}

interface ActivePress {
    pointerId: number;
    btn: HTMLElement;
    repeatDelayTimer: number | null;
    repeatIntervalTimer: number | null;
    didRepeat: boolean;
    cancelled: boolean;
}

export class ButtonFeedbackController {
    private active: ActivePress | null = null;
    private afterglowTimers = new WeakMap<HTMLElement, number>();
    private repeatTickTimers = new WeakMap<HTMLElement, number>();
    private suppressedClicks = new WeakSet<HTMLElement>();
    private suppressTimers = new WeakMap<HTMLElement, number>();
    private opts: ButtonFeedbackOptions;

    constructor(container: HTMLElement, opts: ButtonFeedbackOptions) {
        this.opts = opts;
        container.addEventListener('pointerdown', this.handlePointerDown);
    }

    public flashAfterglow(btn: HTMLElement) {
        if (this.opts.shouldAfterglow && !this.opts.shouldAfterglow(btn)) return;
        btn.classList.add('is-afterglow');
        const prev = this.afterglowTimers.get(btn);
        if (prev !== undefined) window.clearTimeout(prev);
        const timer = window.setTimeout(() => {
            btn.classList.remove('is-afterglow');
            this.afterglowTimers.delete(btn);
        }, AFTERGLOW_MS);
        this.afterglowTimers.set(btn, timer);
    }

    public consumeSuppressedClick(btn: HTMLElement): boolean {
        if (!this.suppressedClicks.has(btn)) return false;
        this.suppressedClicks.delete(btn);
        const timer = this.suppressTimers.get(btn);
        if (timer !== undefined) {
            window.clearTimeout(timer);
            this.suppressTimers.delete(btn);
        }
        return true;
    }

    public reset() {
        const cur = this.active;
        if (!cur) return;
        this.clearRepeatTimers(cur);
        cur.btn.classList.remove('is-pressed', 'is-repeat-tick');
        this.active = null;
        this.detachWindowListeners();
        if (cur.didRepeat) this.opts.onRepeatEnd?.(cur.btn);
    }

    private suppressNextClick(btn: HTMLElement) {
        this.suppressedClicks.add(btn);
        const prev = this.suppressTimers.get(btn);
        if (prev !== undefined) window.clearTimeout(prev);
        const timer = window.setTimeout(() => {
            this.suppressedClicks.delete(btn);
            this.suppressTimers.delete(btn);
        }, SUPPRESS_CLICK_MS);
        this.suppressTimers.set(btn, timer);
    }

    private spawnHalo(btn: HTMLElement) {
        const existing = btn.querySelectorAll('.btn-halo');
        if (existing.length >= 2) existing[0].remove();
        const halo = document.createElement('span');
        halo.className = 'btn-halo';
        halo.setAttribute('aria-hidden', 'true');
        btn.appendChild(halo);
        window.setTimeout(() => halo.remove(), HALO_MS);
    }

    private pulseRepeat(btn: HTMLElement) {
        btn.classList.remove('is-repeat-tick');
        void btn.offsetWidth;
        btn.classList.add('is-repeat-tick');
        const prev = this.repeatTickTimers.get(btn);
        if (prev !== undefined) window.clearTimeout(prev);
        const timer = window.setTimeout(() => {
            btn.classList.remove('is-repeat-tick');
            this.repeatTickTimers.delete(btn);
        }, 120);
        this.repeatTickTimers.set(btn, timer);
        this.spawnHalo(btn);
    }

    private clearRepeatTimers(press: ActivePress) {
        if (press.repeatDelayTimer !== null) {
            window.clearTimeout(press.repeatDelayTimer);
            press.repeatDelayTimer = null;
        }
        if (press.repeatIntervalTimer !== null) {
            window.clearInterval(press.repeatIntervalTimer);
            press.repeatIntervalTimer = null;
        }
    }

    private hitTest(btn: HTMLElement, x: number, y: number): { strict: boolean; loose: boolean } {
        const rect = btn.getBoundingClientRect();
        if (rect.width === 0 && rect.height === 0) return { strict: true, loose: true };
        const strict = x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom;
        const slopX = Math.max(SLOP_MIN_PX, rect.width * SLOP_RATIO);
        const slopY = Math.max(SLOP_MIN_PX, rect.height * SLOP_RATIO);
        const loose = x >= rect.left - slopX && x <= rect.right + slopX && y >= rect.top - slopY && y <= rect.bottom + slopY;
        return { strict, loose };
    }

    private attachWindowListeners() {
        window.addEventListener('pointermove', this.handleWindowPointerMove);
        window.addEventListener('pointerup', this.handleWindowPointerEnd);
        window.addEventListener('pointercancel', this.handleWindowPointerEnd);
        window.addEventListener('blur', this.handleAbort);
        document.addEventListener('visibilitychange', this.handleVisibilityChange);
    }

    private detachWindowListeners() {
        window.removeEventListener('pointermove', this.handleWindowPointerMove);
        window.removeEventListener('pointerup', this.handleWindowPointerEnd);
        window.removeEventListener('pointercancel', this.handleWindowPointerEnd);
        window.removeEventListener('blur', this.handleAbort);
        document.removeEventListener('visibilitychange', this.handleVisibilityChange);
    }

    private handleVisibilityChange = () => {
        if (document.hidden) this.reset();
    };

    private handleAbort = () => {
        this.reset();
    };

    private handlePointerDown = (e: PointerEvent) => {
        if (e.button !== 0 && e.pointerType === 'mouse') return;
        const btn = this.opts.resolveButton(e.target);
        if (!btn) return;
        const isNativeSwitch = e.target instanceof Element && e.target.classList.contains('native-haptic-switch');
        if (!isNativeSwitch) e.preventDefault();

        const interactive = this.opts.isInteractive
            ? this.opts.isInteractive(btn)
            : !btn.hasAttribute('disabled') && !btn.closest('[hidden]');
        if (!interactive) return;

        if (this.active) this.reset();

        const press: ActivePress = {
            pointerId: e.pointerId,
            btn,
            repeatDelayTimer: null,
            repeatIntervalTimer: null,
            didRepeat: false,
            cancelled: false,
        };
        this.active = press;
        btn.classList.add('is-pressed');
        this.spawnHalo(btn);
        this.attachWindowListeners();

        if (this.opts.isRepeatable?.(btn) && this.opts.onRepeat) {
            const fireRepeat = () => {
                if (this.active !== press || press.cancelled) return;
                if (btn.closest('[hidden]') || !btn.isConnected) {
                    this.reset();
                    return;
                }
                const fired = this.opts.onRepeat!(btn);
                if (fired !== false) {
                    press.didRepeat = true;
                    this.pulseRepeat(btn);
                    this.opts.onHaptic?.();
                }
            };
            press.repeatDelayTimer = window.setTimeout(() => {
                if (this.active !== press || press.cancelled) return;
                fireRepeat();
                press.repeatIntervalTimer = window.setInterval(fireRepeat, REPEAT_INTERVAL_MS);
            }, REPEAT_DELAY_MS);
        }
    };

    private handleWindowPointerMove = (e: PointerEvent) => {
        const press = this.active;
        if (!press || e.pointerId !== press.pointerId) return;
        const { loose } = this.hitTest(press.btn, e.clientX, e.clientY);
        if (!loose) {
            press.cancelled = true;
            press.btn.classList.remove('is-pressed');
            this.clearRepeatTimers(press);
        } else if (press.cancelled && !press.didRepeat) {
            press.cancelled = false;
            press.btn.classList.add('is-pressed');
        }
    };

    private handleWindowPointerEnd = (e: PointerEvent) => {
        const press = this.active;
        if (!press || e.pointerId !== press.pointerId) return;
        const { btn, didRepeat } = press;
        const cancelled = press.cancelled || e.type === 'pointercancel';
        this.clearRepeatTimers(press);
        btn.classList.remove('is-pressed', 'is-repeat-tick');
        this.active = null;
        this.detachWindowListeners();

        if (didRepeat) {
            this.suppressNextClick(btn);
            this.flashAfterglow(btn);
            this.opts.onRepeatEnd?.(btn);
            return;
        }

        if (cancelled) {
            this.suppressNextClick(btn);
            return;
        }

        const { strict, loose } = this.hitTest(btn, e.clientX, e.clientY);
        if (!loose) {
            this.suppressNextClick(btn);
            return;
        }

        this.flashAfterglow(btn);
        if (!strict) {
            this.suppressNextClick(btn);
            this.opts.onSlopActivate(btn);
            if (!btn.closest('.native-haptic-target')) this.opts.onHaptic?.();
        }
    };
}
